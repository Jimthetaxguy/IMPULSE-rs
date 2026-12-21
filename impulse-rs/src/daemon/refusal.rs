//! Recognize known refusals in a failed request's error (ADR-0025 rule 16).
//!
//! Most refusals already have a typed error where they are raised: the governed
//! task ledger's [`GovernedTaskStateError`], the memory review's
//! [`MemoryCandidateDecisionError`], the operator-class gate's
//! [`ActorProvenanceError`], request field validation's [`ValidationError`], the
//! request contracts' [`GovernedTaskContractError`] and
//! [`MemoryWiringContractError`], and the page request's [`TaskPageError`].
//! Where none exists the site raises a [`RefusalError`] with its unchanged
//! message. This module maps any of those, found anywhere in an `anyhow` chain,
//! to the wire [`Refusal`] that `respond_error` attaches to the `Error`
//! response. Everything else stays a plain error with no refusal.

use impulse_ops::governed_task::GovernedTaskContractError;
use impulse_ops::memory_wiring::MemoryWiringContractError;
use impulse_ops::refusal::{Refusal, RefusalCode, RefusalError};
use impulse_ops::task_listing::TaskPageError;

use super::actor_provenance::ActorProvenanceError;
use crate::state::{GovernedTaskStateError, MemoryCandidateDecisionError, StoredStateError};
use crate::validate::ValidationError;

/// Marks a governed-task receipt the ledger refused *after* the producer's
/// side effect ran (a promotion, verification run or Supervisor turn).
///
/// The ledger's refusal there can be a `RevisionConflict` (the task moved while
/// the effect ran), but answering it with a `RevisionConflict` refusal would
/// tell the client to re-read and retry, and a retry under a fresh request id
/// reruns the side effect. The effect's outcome is unknown, not refused: the
/// reservation journal closes it as needs-rerun, and only a replay of the same
/// request id is safe. So nothing below this marker is a refusal. The pre-check
/// ([`super::handlers::require_producer_request_state`]) raises its
/// `RevisionConflict` before anything runs and is not marked, so a stale
/// producer request is still refused as a revision conflict.
///
/// Transparent: `Display`, `{:#}` and `source()` are the wrapped error's.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub(crate) struct ReceiptRefusedAfterEffect(anyhow::Error);

impl ReceiptRefusedAfterEffect {
    pub(crate) fn wrap(error: anyhow::Error) -> anyhow::Error {
        if error.is::<Self>() {
            return error;
        }
        anyhow::Error::new(Self(error))
    }
}

/// The first known refusal in `error`'s chain, outermost first.
///
/// The walk stops at a [`StoredStateError`]: what lies below it failed while
/// loading or re-validating state already on disk, so even a type that would
/// otherwise mean a caller mistake (a foreign project id or an invalid
/// registration in a stored record) is the daemon's problem, not the caller's,
/// and the response carries no refusal. It stops at a
/// [`ReceiptRefusedAfterEffect`] for the same reason: see there.
pub(crate) fn refusal_of(error: &anyhow::Error) -> Option<Refusal> {
    for cause in error.chain() {
        if cause.downcast_ref::<StoredStateError>().is_some()
            || cause.downcast_ref::<ReceiptRefusedAfterEffect>().is_some()
        {
            return None;
        }
        if let Some(refusal) = refusal_of_cause(cause) {
            return Some(refusal);
        }
    }
    None
}

/// The refusal one error in a chain stands for, if any.
pub(crate) fn refusal_of_cause(error: &(dyn std::error::Error + 'static)) -> Option<Refusal> {
    if let Some(error) = error.downcast_ref::<RefusalError>() {
        return Some(error.refusal());
    }
    if let Some(error) = error.downcast_ref::<GovernedTaskStateError>() {
        return governed_task_refusal(error);
    }
    if let Some(error) = error.downcast_ref::<MemoryCandidateDecisionError>() {
        return memory_decision_refusal(error);
    }
    if let Some(error) = error.downcast_ref::<ActorProvenanceError>() {
        return actor_provenance_refusal(error);
    }
    if error.downcast_ref::<ValidationError>().is_some()
        || error.downcast_ref::<TaskPageError>().is_some()
        || error.downcast_ref::<GovernedTaskContractError>().is_some()
        || error.downcast_ref::<MemoryWiringContractError>().is_some()
    {
        return Some(Refusal::new(RefusalCode::InvalidRequest));
    }
    None
}

fn governed_task_refusal(error: &GovernedTaskStateError) -> Option<Refusal> {
    match error {
        GovernedTaskStateError::RevisionConflict { current, .. } => {
            Some(Refusal::revision_conflict(*current))
        }
        GovernedTaskStateError::ProjectMismatch { .. } => {
            Some(Refusal::new(RefusalCode::ProjectMismatch))
        }
        GovernedTaskStateError::NotFound(_) => Some(Refusal::new(RefusalCode::NotFound)),
        GovernedTaskStateError::Contract(_) => Some(Refusal::new(RefusalCode::InvalidRequest)),
        // Not one of rule 16's codes. A fenced write and a reused request id
        // are refusals a retry cannot fix, and a workspace mismatch or a bad
        // transition depends on state the code alone does not describe; they
        // stay plain errors with their messages.
        GovernedTaskStateError::AlreadyExists(_)
        | GovernedTaskStateError::WorkspaceMismatch { .. }
        | GovernedTaskStateError::IdempotencyConflict { .. }
        | GovernedTaskStateError::IdempotencyPayloadConflict { .. }
        | GovernedTaskStateError::InvalidTransition(_)
        | GovernedTaskStateError::Fenced { .. } => None,
    }
}

fn memory_decision_refusal(error: &MemoryCandidateDecisionError) -> Option<Refusal> {
    match error {
        MemoryCandidateDecisionError::RevisionConflict { current, .. } => {
            Some(Refusal::revision_conflict(*current))
        }
        MemoryCandidateDecisionError::NotFound(_) => Some(Refusal::new(RefusalCode::NotFound)),
        MemoryCandidateDecisionError::ProjectMismatch { .. } => {
            Some(Refusal::new(RefusalCode::ProjectMismatch))
        }
        // Not one of rule 16's codes: a reused request id or a terminal
        // decision cannot be fixed by retrying, and a superseded candidate or
        // an unfinished log append depends on state the code alone does not
        // describe. They stay plain errors with their messages.
        MemoryCandidateDecisionError::IdempotencyPayloadConflict { .. }
        | MemoryCandidateDecisionError::AlreadyDecided { .. }
        | MemoryCandidateDecisionError::SupersededCandidate { .. }
        | MemoryCandidateDecisionError::InterruptedDecision { .. }
        | MemoryCandidateDecisionError::ForeignUncommittedTail { .. } => None,
    }
}

fn actor_provenance_refusal(error: &ActorProvenanceError) -> Option<Refusal> {
    match error {
        ActorProvenanceError::OperatorClassRequired { .. }
        | ActorProvenanceError::PeerUidMismatch { .. }
        | ActorProvenanceError::CapabilityRejected => Some(Refusal::new(RefusalCode::Unauthorized)),
        ActorProvenanceError::MalformedCapability => {
            Some(Refusal::new(RefusalCode::InvalidRequest))
        }
        // The daemon could not mint a capability, or the platform could not
        // report the peer's credentials: a failure on the daemon's side, not
        // an authorization decision about the caller.
        ActorProvenanceError::CapabilityUnavailable
        | ActorProvenanceError::PeerCredentialsUnavailable => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn a_refusal_deep_in_a_context_chain_is_found() {
        let error = anyhow::Error::from(GovernedTaskStateError::RevisionConflict {
            expected: 1,
            current: 4,
        })
        .context("Failed to persist governed task mutation");
        assert_eq!(refusal_of(&error), Some(Refusal::revision_conflict(4)));
    }

    #[test]
    fn nothing_below_a_stored_state_failure_is_a_refusal() {
        let stored = Err::<(), _>(anyhow::Error::from(
            GovernedTaskStateError::ProjectMismatch {
                expected: "`a`".into(),
                received: "b".into(),
            },
        ))
        .context("Invalid stored governed task")
        .unwrap_err();
        let message = format!("{stored:#}");
        let error = Err::<(), _>(StoredStateError::wrap(stored))
            .context("Failed to record a memory decision")
            .unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            format!("Failed to record a memory decision: {message}")
        );
        assert_eq!(refusal_of(&error), None);
    }

    #[test]
    fn an_unrecognized_error_has_no_refusal() {
        let error = anyhow::anyhow!("disk full");
        assert_eq!(refusal_of(&error), None);
        let error = anyhow::Error::from(GovernedTaskStateError::InvalidTransition(
            "nope".to_string(),
        ));
        assert_eq!(refusal_of(&error), None);
        // The platform could not report the peer's credentials: not an
        // authorization decision about the caller.
        let error = anyhow::Error::from(ActorProvenanceError::PeerCredentialsUnavailable);
        assert_eq!(refusal_of(&error), None);
    }

    #[test]
    fn each_typed_source_maps_to_its_code() {
        let cases: Vec<(anyhow::Error, RefusalCode)> = vec![
            (
                ActorProvenanceError::OperatorClassRequired { request: "X" }.into(),
                RefusalCode::Unauthorized,
            ),
            (
                GovernedTaskStateError::ProjectMismatch {
                    expected: "`a`".into(),
                    received: "b".into(),
                }
                .into(),
                RefusalCode::ProjectMismatch,
            ),
            (
                TaskPageError::InvalidCursor.into(),
                RefusalCode::InvalidRequest,
            ),
            (
                ValidationError::ControlChars { field: "name" }.into(),
                RefusalCode::InvalidRequest,
            ),
            (
                RefusalError::with_code(RefusalCode::NotFound, "gone").into(),
                RefusalCode::NotFound,
            ),
        ];
        for (error, code) in cases {
            let error = Err::<(), _>(error).context("outer").unwrap_err();
            assert_eq!(refusal_of(&error).map(|r| r.code), Some(code), "{error:#}");
        }
    }
}

/// Each covered code, produced through the daemon's own dispatcher with the
/// message text it always had.
#[cfg(test)]
mod through_the_dispatcher {
    use std::sync::Arc;

    use impulse_ops::governed_task::{
        GovernedActor, GovernedActorKind, GovernedRequestId, GovernedTaskId, GovernedTaskMutation,
        GovernedTaskMutationRequest, GovernedTaskRegistration, GovernedTaskRun,
    };
    use impulse_ops::memory_candidate::MemoryCandidateId;
    use impulse_ops::memory_wiring::{
        DecideMemoryCandidateRequest, MemoryCandidateDecisionInput, MemoryCandidateDecisionKind,
    };
    use impulse_ops::refusal::{Refusal, RefusalCode};
    use impulse_ops::task_listing::ListGovernedTasksPageRequest;
    use tokio::sync::RwLock;

    use crate::daemon::actor_provenance::ConnectionClass;
    use crate::daemon::handlers::{process_request, ProcessRequestContext};
    use crate::daemon::protocol::{DaemonRequest, DaemonResponse};
    use crate::state::test_support::state;
    use crate::state::State;

    async fn dispatch(
        state: &Arc<State>,
        request: DaemonRequest,
        connection_class: ConnectionClass,
    ) -> DaemonResponse {
        let registry = crate::tooling::ToolRegistry::new();
        let tool_context = crate::tooling::ToolContext::default();
        let terminal_telemetry = Arc::new(RwLock::new(
            crate::ops_workbench::TerminalOpsTelemetryStore::default(),
        ));
        let supervisor_session_override = Arc::new(RwLock::new(None));
        let conflict_resolver = Arc::new(RwLock::new(
            crate::agent::coordinator::ConflictResolver::new(),
        ));
        let delegation_tracker = Arc::new(RwLock::new(crate::delegation::DelegationTracker::new()));
        let cached_agent = Arc::new(tokio::sync::Mutex::new(None));
        process_request(
            request,
            ProcessRequestContext {
                state: Arc::clone(state),
                registry: &registry,
                tool_context: &tool_context,
                terminal_telemetry: &terminal_telemetry,
                supervisor_session_override: &supervisor_session_override,
                conflict_resolver: &conflict_resolver,
                delegation_tracker: &delegation_tracker,
                cached_agent: &cached_agent,
                connection_class,
            },
        )
        .await
    }

    fn refused(response: DaemonResponse) -> (String, Option<Refusal>) {
        match response {
            DaemonResponse::Error { message, refusal } => (message, refusal),
            other => panic!("expected an Error response, received {other:?}"),
        }
    }

    fn register(state: &State, suffix: &str) -> GovernedTaskRun {
        let root = state.storage().base_path().parent().unwrap();
        state
            .register_governed_task(
                GovernedTaskRegistration::builder(
                    format!("register-{suffix}"),
                    format!("task-{suffix}"),
                    "impulse-test",
                    root.display().to_string(),
                    "exercise typed refusals",
                    "worker-1",
                    "codex",
                )
                .build()
                .unwrap(),
            )
            .unwrap()
    }

    fn mark_running(
        project_id: &str,
        task_id: &str,
        request_id: &str,
        expected_revision: u64,
    ) -> DaemonRequest {
        DaemonRequest::MutateGovernedTask {
            request: GovernedTaskMutationRequest {
                request_id: GovernedRequestId::try_new(request_id).unwrap(),
                project_id: project_id.to_string(),
                task_id: GovernedTaskId::try_new(task_id).unwrap(),
                expected_revision,
                mutation: GovernedTaskMutation::MarkRunning {
                    actor: GovernedActor {
                        kind: GovernedActorKind::System,
                        id: "desktop".to_string(),
                    },
                },
                fencing_generation: None,
            },
        }
    }

    fn memory_decision(
        project_id: &str,
        candidate_id: &str,
        expected_ledger_revision: u64,
    ) -> DaemonRequest {
        DaemonRequest::DecideMemoryCandidate {
            request: DecideMemoryCandidateRequest {
                decision: MemoryCandidateDecisionInput {
                    request_id: GovernedRequestId::try_new("decide-1").unwrap(),
                    project_id: project_id.to_string(),
                    candidate_id: MemoryCandidateId::try_new(candidate_id).unwrap(),
                    decision: MemoryCandidateDecisionKind::Promote,
                    actor: GovernedActor {
                        kind: GovernedActorKind::Operator,
                        id: "operator".to_string(),
                    },
                    expected_ledger_revision,
                },
            },
        }
    }

    #[tokio::test]
    async fn a_stale_governed_mutation_is_a_revision_conflict_naming_the_current_revision() {
        let (_root, state) = state();
        let task = register(&state, "stale");
        let (message, refusal) = refused(
            dispatch(
                &state,
                mark_running("impulse-test", task.id.as_str(), "running-stale", 5),
                ConnectionClass::Operator,
            )
            .await,
        );
        assert_eq!(
            message,
            format!(
                "governed task revision conflict: expected 5, current {}",
                task.revision
            )
        );
        assert_eq!(refusal, Some(Refusal::revision_conflict(task.revision)));
    }

    #[tokio::test]
    async fn a_mutation_of_a_missing_task_is_not_found() {
        let (_root, state) = state();
        let (message, refusal) = refused(
            dispatch(
                &state,
                mark_running("impulse-test", "task-missing", "running-missing", 0),
                ConnectionClass::Operator,
            )
            .await,
        );
        assert_eq!(message, "governed task `task-missing` was not found");
        assert_eq!(refusal, Some(Refusal::new(RefusalCode::NotFound)));
    }

    #[tokio::test]
    async fn another_project_is_a_project_mismatch() {
        let (_root, state) = state();
        for request in [
            DaemonRequest::GetGovernedTask {
                project_id: "someone-else".to_string(),
                task_id: GovernedTaskId::try_new("task-x").unwrap(),
            },
            mark_running("someone-else", "task-x", "running-x", 0),
            DaemonRequest::ListBlackboardEntries {
                request: impulse_ops::blackboard_wiring::ListBlackboardEntriesRequest {
                    project_id: "someone-else".to_string(),
                    prefix: None,
                    after: None,
                    limit: None,
                },
            },
            memory_decision("someone-else", "candidate-x", 0),
        ] {
            let (message, refusal) =
                refused(dispatch(&state, request, ConnectionClass::Operator).await);
            assert!(message.contains("someone-else"), "{message}");
            assert_eq!(
                refusal,
                Some(Refusal::new(RefusalCode::ProjectMismatch)),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn operator_only_requests_from_a_plain_connection_are_unauthorized() {
        let (_root, state) = state();
        for request in [
            memory_decision("impulse-test", "candidate-x", 0),
            DaemonRequest::RunSupervisorAction {
                action: impulse_ops::SupervisorAction::ResetBaselinePermissions { confirmed: true },
            },
        ] {
            let (message, refusal) =
                refused(dispatch(&state, request, ConnectionClass::NonOperator).await);
            assert!(message.contains("operator-class connection"), "{message}");
            assert_eq!(
                refusal,
                Some(Refusal::new(RefusalCode::Unauthorized)),
                "{message}"
            );
        }
    }

    #[tokio::test]
    async fn memory_decisions_carry_revision_conflict_and_not_found() {
        let (_root, state) = state();
        let revision = state
            .memory_candidate_review_snapshot("impulse-test")
            .unwrap()
            .ledger_revision;

        let (message, refusal) = refused(
            dispatch(
                &state,
                memory_decision("impulse-test", "candidate-x", revision + 3),
                ConnectionClass::Operator,
            )
            .await,
        );
        assert!(message.contains("revision conflict"), "{message}");
        assert_eq!(refusal, Some(Refusal::revision_conflict(revision)));

        let (message, refusal) = refused(
            dispatch(
                &state,
                memory_decision("impulse-test", "candidate-x", revision),
                ConnectionClass::Operator,
            )
            .await,
        );
        assert!(
            message.contains("memory candidate `candidate-x` was not found"),
            "{message}"
        );
        assert_eq!(refusal, Some(Refusal::new(RefusalCode::NotFound)));
    }

    #[tokio::test]
    async fn malformed_requests_are_invalid_requests() {
        let (_root, state) = state();
        let page =
            |cursor: Option<&str>, limit: Option<u32>| DaemonRequest::ListGovernedTasksPage {
                request: ListGovernedTasksPageRequest {
                    project_id: "impulse-test".to_string(),
                    cursor: cursor.map(str::to_string),
                    limit,
                },
            };
        for (request, expected) in [
            (
                DaemonRequest::GetSession {
                    session_id: "../escape".to_string(),
                },
                None,
            ),
            (
                page(None, Some(0)),
                Some("limit must be between 1 and 200, got 0"),
            ),
            (
                page(Some("not-a-cursor"), None),
                Some("cursor is not one this daemon issued"),
            ),
            (
                DaemonRequest::ListBlackboardEntries {
                    request: impulse_ops::blackboard_wiring::ListBlackboardEntriesRequest {
                        project_id: "impulse-test".to_string(),
                        prefix: None,
                        after: None,
                        limit: Some(0),
                    },
                },
                None,
            ),
        ] {
            let (message, refusal) =
                refused(dispatch(&state, request, ConnectionClass::NonOperator).await);
            if let Some(expected) = expected {
                assert_eq!(message, expected);
            }
            assert_eq!(
                refusal,
                Some(Refusal::new(RefusalCode::InvalidRequest)),
                "{message}"
            );
        }
    }

    #[test]
    fn a_stale_producer_request_is_a_revision_conflict() {
        let (_root, state) = state();
        let task = register(&state, "producer");
        let error = crate::daemon::handlers::require_producer_request_state(
            &state,
            &task,
            &GovernedRequestId::try_new("claim-1").unwrap(),
            task.revision + 2,
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "governed task revision conflict: expected {}, current {}",
                task.revision + 2,
                task.revision
            )
        );
        assert_eq!(
            super::refusal_of(&error),
            Some(Refusal::revision_conflict(task.revision))
        );
    }

    /// A request that is fine but trips over a bad record already on disk
    /// (here: the governed task ledger a memory decision re-reads) is the
    /// daemon's failure. The stored record's foreign project id or invalid
    /// registration fails with the same types a bad request would, but the
    /// response must not tell the caller it sent the wrong project or a
    /// malformed request.
    #[tokio::test]
    async fn a_bad_stored_record_is_never_a_caller_refusal() {
        for (field, value, expected_text) in [
            ("project_id", "someone-else", "someone-else"),
            ("task", "   ", "task"),
        ] {
            let (_root, state) = state();
            let task = register(&state, "stored");
            let path = state.storage().path("GOVERNED_TASKS.json");
            let mut ledger: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            ledger["tasks"][task.id.as_str()][field] = serde_json::json!(value);
            std::fs::write(&path, serde_json::to_vec_pretty(&ledger).unwrap()).unwrap();

            let revision = state
                .memory_candidate_review_snapshot("impulse-test")
                .unwrap()
                .ledger_revision;
            let (message, refusal) = refused(
                dispatch(
                    &state,
                    memory_decision("impulse-test", "candidate-x", revision),
                    ConnectionClass::Operator,
                )
                .await,
            );
            assert!(message.contains(expected_text), "{field}: {message}");
            assert_eq!(refusal, None, "{field}: {message}");
        }
    }

    /// A producer's receipt refused as a revision conflict after its side
    /// effect ran carries no refusal: re-reading and retrying would rerun the
    /// effect. The message is unchanged, and the reservation is closed as
    /// needs-rerun so a replay of the same request id is still recognized.
    #[tokio::test]
    async fn a_receipt_conflict_after_the_side_effect_ran_is_not_a_refusal() {
        let (_root, state) = state();
        let task = register(&state, "after-effect");
        let stale = task.revision;
        let request_id = GovernedRequestId::try_new("verify-after-effect").unwrap();
        let effect_state = Arc::clone(&state);
        let task_id = task.id.clone();
        let error = crate::daemon::governed_wiring::reserved_producer(
            &state,
            &task.id,
            stale,
            &request_id,
            crate::state::ProducerKind::Verification,
            || async move {
                // The "side effect": the task moves on while it runs.
                effect_state
                    .mutate_governed_task(
                        match mark_running(
                            "impulse-test",
                            task_id.as_str(),
                            "concurrent-move",
                            stale,
                        ) {
                            DaemonRequest::MutateGovernedTask { request } => request,
                            _ => unreachable!(),
                        },
                    )
                    .unwrap();
                match mark_running("impulse-test", task_id.as_str(), "receipt", stale) {
                    DaemonRequest::MutateGovernedTask { request } => Ok(request),
                    _ => unreachable!(),
                }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "governed task revision conflict: expected {stale}, current {}",
                stale + 1
            )
        );
        assert_eq!(super::refusal_of(&error), None);
        assert!(state
            .pending_rerun_reason(
                &task.id,
                crate::state::ProducerKind::Verification,
                &request_id
            )
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn an_unrecognized_failure_stays_a_plain_error() {
        let (_root, state) = state();
        let (message, refusal) = refused(
            dispatch(
                &state,
                DaemonRequest::GetSession {
                    session_id: "no-such-session".to_string(),
                },
                ConnectionClass::NonOperator,
            )
            .await,
        );
        assert_eq!(message, "Session not found");
        assert_eq!(refusal, None);
    }
}
