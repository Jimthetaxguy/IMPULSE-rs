//! Operator-class recording of capability evidence (ADR-0025 rules 7 and 8):
//! the evidence mutation is written by the daemon's own system actor and is
//! accepted over the socket only from an operator-class connection.
//!
//! A launcher probes the runtime ([`impulse_ops::capability_evidence::probe_at_launch`])
//! and hands the evidence here. It is recorded on the governed task through the
//! ordinary mutation path, so it is revision-checked, idempotent, and replayed
//! on load like every other transition. When the evidence lowers a mandatory
//! capability the task's role depends on, the record moves review to
//! `escalated` with an event naming the capability, and a running instance is
//! stopped through the adapter's `terminate`.
//!
//! Not wired into a live launch yet: the desktop drives `TerminalBackend`
//! directly rather than through a `RuntimeAdapter` (ADR-0025 rule 5, "Built so
//! far"), so nothing calls these functions outside tests until that move.

use std::time::Duration;

use anyhow::{Context, Result};
use impulse_ops::agent_registry::AgentPlatformId;
use impulse_ops::capability_evidence::{stop_after_downgrade, CapabilityEvidence};
use impulse_ops::governed_task::{
    GovernedActor, GovernedActorKind, GovernedCapabilityEvidence, GovernedRequestId,
    GovernedTaskId, GovernedTaskMutation, GovernedTaskMutationRequest, GovernedTaskRun,
};
use impulse_ops::runtime_adapter::{
    RuntimeAdapter, RuntimeAdapterError, RuntimeInstanceId, RuntimeTermination,
};
use sha2::{Digest, Sha256};

use super::governed_task::GovernedTaskStateError;
use super::State;

/// The actor id the daemon records evidence under.
pub const CAPABILITY_EVIDENCE_ACTOR_ID: &str = "impulse-daemon";

/// How often a record is retried when another mutation moved the revision
/// between reading the task and writing the evidence.
const REVISION_RETRIES: usize = 3;

/// What recording one piece of evidence did.
#[derive(Debug)]
pub struct CapabilityEvidenceOutcome {
    /// The task after the record.
    pub task: GovernedTaskRun,
    /// The evidence record on the task.
    pub record: GovernedCapabilityEvidence,
    /// The running instance's stop, when the evidence lowered a capability the
    /// task depends on and an instance was given.
    pub termination: Option<Result<RuntimeTermination, RuntimeAdapterError>>,
}

/// A running instance the daemon may stop on a downgrade.
pub struct RunningInstance<'a> {
    pub adapter: &'a dyn RuntimeAdapter,
    pub instance: &'a RuntimeInstanceId,
    /// How long `terminate` waits before forcing the stop.
    pub grace: Duration,
}

/// The request id under which `evidence` is recorded on `task_id`. The same
/// evidence for the same task always maps to the same id, so a retried record
/// replays through the ledger's idempotency receipt instead of appending.
pub fn capability_evidence_request_id(
    task_id: &GovernedTaskId,
    evidence: &CapabilityEvidence,
) -> Result<GovernedRequestId> {
    let payload = serde_json::to_vec(&(task_id, evidence))
        .context("Failed to serialize capability evidence for its request id")?;
    let digest = Sha256::digest(&payload);
    GovernedRequestId::try_new(format!("capability-evidence-{digest:x}"))
        .context("Failed to build the capability evidence request id")
}

impl State {
    /// The newest evidence recorded for `platform` on any governed task in
    /// this project: the previous launch rule 8 compares versions with.
    pub fn latest_capability_evidence(
        &self,
        platform: &AgentPlatformId,
    ) -> Result<Option<CapabilityEvidence>> {
        let latest = self
            .all_governed_tasks()?
            .into_iter()
            .flat_map(|task| task.capability_evidence)
            .filter(|record| &record.evidence.platform == platform)
            .max_by(|left, right| {
                // RFC 3339 strings compare correctly once parsed; fall back to
                // the string when a stored value does not parse.
                let parse = |value: &str| chrono::DateTime::parse_from_rfc3339(value).ok();
                parse(&left.recorded_at)
                    .cmp(&parse(&right.recorded_at))
                    .then_with(|| left.recorded_at.cmp(&right.recorded_at))
            })
            .map(|record| record.evidence);
        Ok(latest)
    }

    /// Record `evidence` on a governed task (ADR-0025 rules 7 and 8). The task
    /// moves to `escalated` when the evidence lowers a mandatory capability its
    /// role depends on; the returned record says what was lowered. Recording
    /// the same evidence again replays and changes nothing.
    ///
    /// Private on purpose: it escalates without stopping anything, so callers
    /// go through [`Self::apply_capability_evidence`], which also stops the
    /// running instance it is given.
    fn record_capability_evidence(
        &self,
        project_id: &str,
        task_id: &GovernedTaskId,
        evidence: CapabilityEvidence,
    ) -> Result<(GovernedTaskRun, GovernedCapabilityEvidence)> {
        let request_id = capability_evidence_request_id(task_id, &evidence)?;
        let mut attempt = 0;
        let task = loop {
            let current = self
                .get_governed_task(project_id, task_id)?
                .ok_or_else(|| GovernedTaskStateError::NotFound(task_id.clone()))?;
            let request = GovernedTaskMutationRequest {
                request_id: request_id.clone(),
                project_id: project_id.to_string(),
                task_id: task_id.clone(),
                expected_revision: current.revision,
                mutation: GovernedTaskMutation::RecordCapabilityEvidence {
                    actor: GovernedActor {
                        kind: GovernedActorKind::System,
                        id: CAPABILITY_EVIDENCE_ACTOR_ID.to_string(),
                    },
                    evidence: evidence.clone(),
                },
                fencing_generation: None,
            };
            match self.mutate_governed_task(request) {
                Ok(task) => break task,
                Err(error)
                    if attempt < REVISION_RETRIES
                        && matches!(
                            error.downcast_ref::<GovernedTaskStateError>(),
                            Some(GovernedTaskStateError::RevisionConflict { .. })
                        ) =>
                {
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        };
        let record = task
            .capability_evidence
            .iter()
            .rev()
            .find(|record| record.evidence == evidence)
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!("recorded capability evidence is missing from task `{task_id}`")
            })?;
        Ok((task, record))
    }

    /// Record `evidence` and, when it lowers a capability the task depends on,
    /// stop `running` through its adapter's `terminate` (ADR-0025 rule 8).
    /// The record is written first, so a stop that fails still leaves the task
    /// escalated; the stop's result is returned for the caller to report.
    pub fn apply_capability_evidence(
        &self,
        project_id: &str,
        task_id: &GovernedTaskId,
        evidence: CapabilityEvidence,
        running: Option<RunningInstance<'_>>,
    ) -> Result<CapabilityEvidenceOutcome> {
        let (task, record) = self.record_capability_evidence(project_id, task_id, evidence)?;
        let termination = match running {
            Some(running) if !record.lowered.is_empty() => Some(stop_after_downgrade(
                running.adapter,
                running.instance,
                running.grace,
            )),
            _ => None,
        };
        Ok(CapabilityEvidenceOutcome {
            task,
            record,
            termination,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use impulse_ops::capability_evidence::{CapabilityObservation, ObservedLevel, ProbeOutcome};
    use impulse_ops::governed_task::{
        GovernedExecutionState, GovernedReviewState, GovernedTaskEventKind,
        GovernedTaskRegistration,
    };
    use impulse_ops::role_assignment::{
        AgentRoleAssignment, AgentRoleId, EnforcementStrength, RoleCapabilityRequirement,
        RuntimeCapabilityId, RuntimeCapabilitySupport,
    };
    use impulse_ops::runtime_adapter::{
        LaunchSpec, RuntimeDescriptor, RuntimeEventReceiver, RuntimeSize, RuntimeStatus,
        RuntimeTransport,
    };

    use super::*;
    use crate::state::governed_task::tests::{self as governed_tests, state};

    const PLATFORM: &str = "codex";

    fn platform() -> AgentPlatformId {
        AgentPlatformId::try_new(PLATFORM).unwrap()
    }

    fn capability(value: &str) -> RuntimeCapabilityId {
        RuntimeCapabilityId::try_new(value).unwrap()
    }

    /// A task whose role depends on `workspace.target` at `mediated` and
    /// optionally wants `filesystem.scoped` at `structural`.
    fn register(state: &State, task: &str) -> GovernedTaskRun {
        let assignment = AgentRoleAssignment {
            role: AgentRoleId::try_new("reviewer").unwrap(),
            requirements: vec![
                RoleCapabilityRequirement {
                    capability: capability("workspace.target"),
                    minimum_enforcement: EnforcementStrength::Mediated,
                    mandatory: true,
                },
                RoleCapabilityRequirement {
                    capability: capability("filesystem.scoped"),
                    minimum_enforcement: EnforcementStrength::Structural,
                    mandatory: false,
                },
            ],
        };
        let compatibility = impulse_ops::role_assignment::evaluate_role_compatibility(
            &platform(),
            &[
                RuntimeCapabilitySupport {
                    capability: capability("workspace.target"),
                    enforcement: EnforcementStrength::Mediated,
                },
                RuntimeCapabilitySupport {
                    capability: capability("filesystem.scoped"),
                    enforcement: EnforcementStrength::Mediated,
                },
            ],
            &assignment,
        )
        .unwrap();
        let workspace = state
            .canonical_project_root()
            .unwrap()
            .display()
            .to_string();
        let registration = GovernedTaskRegistration::builder(
            format!("register-{task}"),
            task,
            state.governed_project_id(),
            workspace,
            "Review the change",
            "worker-1",
            PLATFORM,
        )
        .role_assignment(assignment)
        .role_compatibility(compatibility)
        .build()
        .unwrap();
        state.register_governed_task(registration).unwrap()
    }

    fn evidence(version: &str, level: Option<EnforcementStrength>) -> CapabilityEvidence {
        CapabilityEvidence {
            platform: platform(),
            instance: None,
            version: Some(version.to_string()),
            probed_at: "2026-12-22T00:00:00+00:00".to_string(),
            outcome: ProbeOutcome::Ok,
            observations: level
                .map(|level| CapabilityObservation {
                    capability: capability("workspace.target"),
                    observed: ObservedLevel::Observed(level),
                })
                .into_iter()
                .collect(),
            replaces_version: None,
        }
    }

    /// An adapter that only records `terminate` calls.
    #[derive(Default)]
    struct Stoppable {
        terminated: Mutex<Vec<RuntimeInstanceId>>,
    }

    impl RuntimeAdapter for Stoppable {
        fn describe(&self) -> RuntimeDescriptor {
            RuntimeDescriptor::new(platform(), RuntimeTransport::Pty)
        }
        fn launch(&self, _spec: LaunchSpec) -> Result<RuntimeInstanceId, RuntimeAdapterError> {
            RuntimeInstanceId::try_new("stub-1")
        }
        fn write_input(
            &self,
            _id: &RuntimeInstanceId,
            _bytes: &[u8],
        ) -> Result<(), RuntimeAdapterError> {
            Ok(())
        }
        fn resize(
            &self,
            _id: &RuntimeInstanceId,
            _size: RuntimeSize,
        ) -> Result<(), RuntimeAdapterError> {
            Ok(())
        }
        fn observe(
            &self,
            id: &RuntimeInstanceId,
        ) -> Result<RuntimeEventReceiver, RuntimeAdapterError> {
            Err(RuntimeAdapterError::AlreadyObserved(id.clone()))
        }
        fn terminate(
            &self,
            id: &RuntimeInstanceId,
            _grace: Duration,
        ) -> Result<RuntimeTermination, RuntimeAdapterError> {
            self.terminated.lock().unwrap().push(id.clone());
            Ok(RuntimeTermination::Graceful)
        }
        fn status(&self, _id: &RuntimeInstanceId) -> Result<RuntimeStatus, RuntimeAdapterError> {
            Ok(RuntimeStatus::Running { pid: None })
        }
    }

    fn running_instance<'a>(
        adapter: &'a Stoppable,
        instance: &'a RuntimeInstanceId,
    ) -> Option<RunningInstance<'a>> {
        Some(RunningInstance {
            adapter,
            instance,
            grace: Duration::from_millis(10),
        })
    }

    #[test]
    fn a_downgrade_escalates_names_the_capability_stops_the_instance_and_is_idempotent() {
        let (_dir, state) = state();
        let task = register(&state, "task-downgrade");
        let project = state.governed_project_id();
        let adapter = Stoppable::default();
        let instance = RuntimeInstanceId::try_new("pty-1").unwrap();
        let lowered = evidence("2.0.0", Some(EnforcementStrength::Advisory));

        let outcome = state
            .apply_capability_evidence(
                &project,
                &task.id,
                lowered.clone(),
                running_instance(&adapter, &instance),
            )
            .unwrap();
        assert_eq!(outcome.task.review_state, GovernedReviewState::Escalated);
        assert_eq!(outcome.task.revision, task.revision + 1);
        assert!(outcome.record.escalated);
        assert_eq!(outcome.record.lowered.len(), 1);
        assert_eq!(
            outcome.record.lowered[0].capability,
            capability("workspace.target")
        );
        let event = outcome.task.events.last().unwrap();
        assert_eq!(event.kind, GovernedTaskEventKind::CapabilityDowngraded);
        assert!(
            event
                .detail
                .contains("workspace.target lowered from mediated to advisory"),
            "{}",
            event.detail
        );
        assert!(matches!(
            outcome.termination,
            Some(Ok(RuntimeTermination::Graceful))
        ));
        assert_eq!(*adapter.terminated.lock().unwrap(), vec![instance.clone()]);

        // The same evidence again replays: no new event, same revision.
        let again = state
            .apply_capability_evidence(&project, &task.id, lowered, None)
            .unwrap();
        assert_eq!(again.task.revision, outcome.task.revision);
        assert_eq!(again.task.capability_evidence.len(), 1);
        assert_eq!(again.record, outcome.record);

        // A later downgrade on the settled task is recorded, escalates
        // nothing new, and still stops a running instance.
        let later = state
            .apply_capability_evidence(
                &project,
                &task.id,
                evidence("2.0.1", Some(EnforcementStrength::Unsupported)),
                running_instance(&adapter, &instance),
            )
            .unwrap();
        assert!(!later.record.escalated);
        assert_eq!(later.task.review_state, GovernedReviewState::Escalated);
        assert_eq!(
            later.task.events.last().unwrap().kind,
            GovernedTaskEventKind::CapabilityEvidenceRecorded
        );
        assert_eq!(adapter.terminated.lock().unwrap().len(), 2);

        // The ledger replays the history on reload.
        let reloaded = State::new(state.storage().base_path().to_path_buf())
            .unwrap()
            .get_governed_task(&project, &task.id)
            .unwrap()
            .unwrap();
        assert_eq!(reloaded, later.task);
    }

    #[test]
    fn evidence_that_lowers_nothing_changes_no_state_and_stops_nothing() {
        let (_dir, state) = state();
        let task = register(&state, "task-confirm");
        let project = state.governed_project_id();
        let adapter = Stoppable::default();
        let instance = RuntimeInstanceId::try_new("pty-2").unwrap();
        let failed = CapabilityEvidence::absent(
            platform(),
            ProbeOutcome::Failed {
                reason: "timed out after 300 ms".to_string(),
            },
            "2026-12-22T00:00:00Z",
        );
        for (index, evidence) in [
            // Confirms the registry level.
            evidence("1.0.0", Some(EnforcementStrength::Mediated)),
            // Would be higher than the registry: confirms, never raises.
            evidence("1.0.1", Some(EnforcementStrength::Structural)),
            // A failed probe is absent evidence.
            failed,
            CapabilityEvidence::absent(
                platform(),
                ProbeOutcome::Unavailable,
                "2026-12-22T00:00:01Z",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let outcome = state
                .apply_capability_evidence(
                    &project,
                    &task.id,
                    evidence,
                    running_instance(&adapter, &instance),
                )
                .unwrap();
            assert_eq!(
                outcome.task.review_state,
                GovernedReviewState::AwaitingClaim
            );
            assert_eq!(
                outcome.task.execution_state,
                GovernedExecutionState::Registered
            );
            assert!(outcome.record.lowered.is_empty());
            assert!(!outcome.record.escalated);
            assert!(outcome.termination.is_none());
            assert_eq!(outcome.task.capability_evidence.len(), index + 1);
            assert_eq!(
                outcome.task.events.last().unwrap().kind,
                GovernedTaskEventKind::CapabilityEvidenceRecorded
            );
        }
        assert!(adapter.terminated.lock().unwrap().is_empty());
    }

    #[test]
    fn evidence_for_another_runtime_kind_or_from_a_non_system_actor_is_refused() {
        let (_dir, state) = state();
        let task = register(&state, "task-refuse");
        let project = state.governed_project_id();
        let mut foreign = evidence("1.0.0", Some(EnforcementStrength::Unsupported));
        foreign.platform = AgentPlatformId::try_new("gemini").unwrap();
        let error = state
            .record_capability_evidence(&project, &task.id, foreign)
            .unwrap_err();
        assert!(error.to_string().contains("runtime kind"), "{error}");

        let forged = GovernedTaskMutationRequest {
            request_id: GovernedRequestId::try_new("forged-evidence").unwrap(),
            project_id: project.clone(),
            task_id: task.id.clone(),
            expected_revision: task.revision,
            mutation: GovernedTaskMutation::RecordCapabilityEvidence {
                actor: GovernedActor {
                    kind: GovernedActorKind::Worker,
                    id: "worker-1".to_string(),
                },
                evidence: evidence("1.0.0", Some(EnforcementStrength::Unsupported)),
            },
            fencing_generation: None,
        };
        assert!(state.mutate_governed_task(forged).is_err());
        let mut invalid = evidence("1.0.0", None);
        invalid.probed_at = "not a time".to_string();
        assert!(state
            .record_capability_evidence(&project, &task.id, invalid)
            .is_err());
        let unchanged = state
            .get_governed_task(&project, &task.id)
            .unwrap()
            .unwrap();
        assert_eq!(unchanged.revision, task.revision);
        assert!(unchanged.capability_evidence.is_empty());
    }

    fn mark_running(state: &State, task: &GovernedTaskRun) -> GovernedTaskRun {
        state
            .mutate_governed_task(governed_tests::mutation(
                task,
                &format!("running-{}", task.id),
                GovernedTaskMutation::MarkRunning {
                    actor: governed_tests::actor(GovernedActorKind::System, "desktop"),
                },
            ))
            .unwrap()
    }

    #[test]
    fn a_downgrade_escalated_task_keeps_its_checkout_until_the_runtime_exit_is_recorded() {
        let (_dir, state) = state();
        let registered = register(&state, "task-running");
        let project = state.governed_project_id();
        let running = mark_running(&state, &registered);
        assert_eq!(running.execution_state, GovernedExecutionState::Running);
        let adapter = Stoppable::default();
        let instance = RuntimeInstanceId::try_new("pty-3").unwrap();

        let outcome = state
            .apply_capability_evidence(
                &project,
                &running.id,
                evidence("2.0.0", Some(EnforcementStrength::Advisory)),
                running_instance(&adapter, &instance),
            )
            .unwrap();
        assert_eq!(outcome.task.review_state, GovernedReviewState::Escalated);
        assert_eq!(
            outcome.task.execution_state,
            GovernedExecutionState::Running
        );
        assert!(
            !crate::state::staged_worktree_is_discardable(&outcome.task),
            "escalated while the Builder may still be writing: not discardable"
        );

        let exited = state
            .mutate_governed_task(governed_tests::mutation(
                &outcome.task,
                "exited-task-running",
                GovernedTaskMutation::MarkRuntimeExited {
                    actor: governed_tests::actor(GovernedActorKind::System, "desktop"),
                    reason: Some("stopped after a capability downgrade".to_string()),
                    exit_kind: Default::default(),
                },
            ))
            .unwrap();
        assert_eq!(exited.review_state, GovernedReviewState::Escalated);
        assert!(crate::state::staged_worktree_is_discardable(&exited));
    }

    #[test]
    fn a_downgrade_escalates_a_task_awaiting_the_operator() {
        let (_dir, state) = state();
        let registered = register(&state, "task-operator");
        let project = state.governed_project_id();
        let running = mark_running(&state, &registered);
        let claimed = governed_tests::claim(&state, &running, "claim-operator");
        let verified = governed_tests::verify(
            &state,
            &claimed,
            "verify-operator",
            impulse_ops::governed_task::GovernedVerificationOutcome::Passed,
        );
        let judged = governed_tests::recommend_accept(&state, &verified, "review-operator");
        assert_eq!(judged.review_state, GovernedReviewState::AwaitingOperator);

        let outcome = state
            .apply_capability_evidence(
                &project,
                &judged.id,
                evidence("2.0.0", Some(EnforcementStrength::Unsupported)),
                None,
            )
            .unwrap();
        assert!(outcome.record.escalated);
        assert_eq!(outcome.task.review_state, GovernedReviewState::Escalated);
        assert_eq!(
            outcome.task.events.last().unwrap().kind,
            GovernedTaskEventKind::CapabilityDowngraded
        );
    }

    #[test]
    fn evidence_on_a_task_without_role_compatibility_is_recorded_and_changes_nothing() {
        let (_dir, state) = state();
        let workspace = state
            .canonical_project_root()
            .unwrap()
            .display()
            .to_string();
        let registration = GovernedTaskRegistration::builder(
            "register-task-no-role",
            "task-no-role",
            state.governed_project_id(),
            workspace,
            "Review the change",
            "worker-1",
            PLATFORM,
        )
        .build()
        .unwrap();
        let task = state.register_governed_task(registration).unwrap();
        assert!(task.role_compatibility.is_none());
        let project = state.governed_project_id();
        let adapter = Stoppable::default();
        let instance = RuntimeInstanceId::try_new("pty-4").unwrap();

        // Evidence that would lower a mandatory capability, and evidence for
        // another runtime kind: with nothing recorded to compare against,
        // both are recorded and neither escalates nor stops anything.
        let mut foreign = evidence("1.0.0", Some(EnforcementStrength::Unsupported));
        foreign.platform = AgentPlatformId::try_new("gemini").unwrap();
        for (index, evidence) in [
            evidence("2.0.0", Some(EnforcementStrength::Unsupported)),
            foreign,
        ]
        .into_iter()
        .enumerate()
        {
            let outcome = state
                .apply_capability_evidence(
                    &project,
                    &task.id,
                    evidence,
                    running_instance(&adapter, &instance),
                )
                .unwrap();
            assert!(outcome.record.lowered.is_empty());
            assert!(!outcome.record.escalated);
            assert!(outcome.termination.is_none());
            assert_eq!(
                outcome.task.review_state,
                GovernedReviewState::AwaitingClaim
            );
            assert_eq!(
                outcome.task.execution_state,
                GovernedExecutionState::Registered
            );
            assert_eq!(outcome.task.capability_evidence.len(), index + 1);
            assert_eq!(
                outcome.task.events.last().unwrap().kind,
                GovernedTaskEventKind::CapabilityEvidenceRecorded
            );
        }
        assert!(adapter.terminated.lock().unwrap().is_empty());
    }

    fn ledger_path(state: &State) -> std::path::PathBuf {
        state.storage().base_path().join("GOVERNED_TASKS.json")
    }

    fn read_ledger(state: &State) -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(ledger_path(state)).unwrap()).unwrap()
    }

    fn reload_error(state: &State, ledger: &serde_json::Value) -> String {
        std::fs::write(ledger_path(state), serde_json::to_vec(ledger).unwrap()).unwrap();
        match State::new(state.storage().base_path().to_path_buf()) {
            Ok(_) => panic!("a tampered ledger loaded"),
            Err(error) => format!("{error:#}"),
        }
    }

    #[test]
    fn the_ledger_schema_needs_version_three_for_evidence_and_replay_checks_it() {
        let (_dir, state) = state();
        let task = register(&state, "task-schema");
        let project = state.governed_project_id();
        // The task's role grant (ADR-0025 rule 12) already needs version 4.
        assert_eq!(read_ledger(&state)["schema_version"], 4);
        state
            .record_capability_evidence(
                &project,
                &task.id,
                evidence("2.0.0", Some(EnforcementStrength::Advisory)),
            )
            .unwrap();
        let ledger = read_ledger(&state);
        assert_eq!(ledger["schema_version"], 4);
        let stored = &ledger["tasks"][task.id.as_str()];
        assert_eq!(stored["review_state"], "escalated");
        assert_eq!(stored["capability_evidence"][0]["escalated"], true);

        // Without the grant, the evidence alone still needs version 3.
        let mut downgraded = ledger.clone();
        downgraded["schema_version"] = serde_json::json!(2);
        downgraded["tasks"][task.id.as_str()]
            .as_object_mut()
            .unwrap()
            .remove("role_grant");
        let error = reload_error(&state, &downgraded);
        assert!(error.contains("capability evidence"), "{error}");
        let mut evidence_only = downgraded.clone();
        evidence_only["schema_version"] = serde_json::json!(3);
        std::fs::write(
            ledger_path(&state),
            serde_json::to_vec(&evidence_only).unwrap(),
        )
        .unwrap();
        State::new(state.storage().base_path().to_path_buf()).unwrap();

        // What the evidence lowered is re-derived on load; a stored value that
        // disagrees fails closed.
        let mut forged = ledger.clone();
        forged["tasks"][task.id.as_str()]["capability_evidence"][0]["escalated"] =
            serde_json::json!(false);
        let error = reload_error(&state, &forged);
        assert!(error.contains("capability evidence"), "{error}");

        let mut raised = ledger.clone();
        raised["tasks"][task.id.as_str()]["capability_evidence"][0]["evidence"]["observations"]
            [0]["observed"] = serde_json::json!({"observed": "structural"});
        let error = reload_error(&state, &raised);
        assert!(!error.is_empty());

        // The untampered ledger still loads.
        std::fs::write(ledger_path(&state), serde_json::to_vec(&ledger).unwrap()).unwrap();
        State::new(state.storage().base_path().to_path_buf()).unwrap();
    }

    #[test]
    fn the_latest_evidence_per_runtime_kind_is_the_previous_launch() {
        let (_dir, state) = state();
        let first = register(&state, "task-first");
        let second = register(&state, "task-second");
        let project = state.governed_project_id();
        assert_eq!(state.latest_capability_evidence(&platform()).unwrap(), None);
        state
            .record_capability_evidence(&project, &first.id, evidence("1.0.0", None))
            .unwrap();
        state
            .record_capability_evidence(&project, &second.id, evidence("1.1.0", None))
            .unwrap();
        let latest = state
            .latest_capability_evidence(&platform())
            .unwrap()
            .unwrap();
        assert_eq!(latest.version.as_deref(), Some("1.1.0"));
        assert_eq!(
            state
                .latest_capability_evidence(&AgentPlatformId::try_new("gemini").unwrap())
                .unwrap(),
            None
        );
    }
}
