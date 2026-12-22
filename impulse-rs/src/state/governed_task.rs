//! Project-bound persistent ledger for governed task runs.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use impulse_ops::capability_evidence::{lowered_requirements, truncate_to_bytes, ProbeOutcome};
use impulse_ops::governed_task::{
    GovernedActor, GovernedActorKind, GovernedCapabilityEvidence, GovernedExecutionState,
    GovernedExitKind, GovernedPromotion, GovernedPromotionInput, GovernedPromotionOutcome,
    GovernedRecordId, GovernedRequestId, GovernedReviewState, GovernedTaskContractError,
    GovernedTaskEvent, GovernedTaskEventKind, GovernedTaskId, GovernedTaskMutation,
    GovernedTaskMutationRequest, GovernedTaskRegistration, GovernedTaskRun, GovernedVerification,
    GovernedVerificationInput, GovernedVerificationOutcome, OperatorAuthentication,
    OperatorDecision, OperatorDecisionInput, OperatorDecisionKind, PromotionBlockedReason,
    SharedRepositoryConfigPin, StagedWorktree, StagedWorktreeInput, StagedWorktreeStatus,
    SupervisorVerdict, SupervisorVerdictInput, SupervisorVerdictKind, WorkerCompletionClaim,
    WorkerCompletionClaimInput, WorldScope, MAX_GOVERNED_COMMANDS, MAX_GOVERNED_COMMAND_ARGS,
    MAX_GOVERNED_COMMAND_ARG_BYTES, MAX_GOVERNED_EVENTS, MAX_GOVERNED_RECORDS_PER_KIND,
    MAX_GOVERNED_REFERENCES, MAX_GOVERNED_REFERENCE_BYTES,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::project_identity::AcceptedProjectIds;
use super::stored_state_error::StoredStateError;
use super::State;
use crate::loop_contract::{
    canonical_json, LoopContract, LoopObservation, LoopReport, LoopTermination, LoopTrip,
    SameErrorObservation, GOVERNED_BUILDER_LOOP_VERSION,
};
use crate::storage::Storage;

const GOVERNED_TASKS_FILE: &str = "GOVERNED_TASKS.json";
/// The newest ledger schema this build writes.
///
/// Version 2 adds worker-lease fencing (`WorkerTakenOver` events, blueprint 2.1
/// change #2). It is written only when a ledger actually holds such an event:
/// every other ledger keeps writing version 1, byte-compatible with builds that
/// predate fencing, so upgrading does not strand a downgrade. A build that does
/// not know version 2 refuses it with "Unsupported governed task ledger schema
/// version 2" instead of failing on an unknown event kind deep in history.
const GOVERNED_TASKS_SCHEMA_VERSION: u32 = 2;
/// Version 3 adds capability evidence (ADR-0025 rules 7 and 8): the
/// `capability_evidence` records and their `CapabilityEvidenceRecorded` and
/// `CapabilityDowngraded` events. Like version 2, it is written only when a
/// ledger holds such a record, so a build that predates it refuses the ledger
/// by its version instead of failing on an unknown event kind.
const GOVERNED_TASKS_CAPABILITY_EVIDENCE_SCHEMA_VERSION: u32 = 3;
/// Version 4 adds role grants (ADR-0025 rules 12 to 14): the `role_grant`
/// resolved at registration. Written only when a ledger holds a grant, so a
/// build that predates grants refuses the ledger by its version instead of
/// dropping the grant the next time it writes.
const GOVERNED_TASKS_ROLE_GRANT_SCHEMA_VERSION: u32 = 4;
/// The pre-fencing schema. Loaded as-is: the migration is purely additive,
/// because every task in it is at lease generation zero.
const GOVERNED_TASKS_LEGACY_SCHEMA_VERSION: u32 = 1;
/// Longest event detail a capability-evidence event writes.
const MAX_CAPABILITY_EVENT_DETAIL_BYTES: usize = 4 * 1024;
const MAX_REASON_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GovernedTaskStateError {
    #[error(transparent)]
    Contract(#[from] GovernedTaskContractError),
    #[error("governed task `{0}` was not found")]
    NotFound(GovernedTaskId),
    #[error("governed task `{0}` is already registered under another request")]
    AlreadyExists(GovernedTaskId),
    /// `expected` lists every accepted id, already quoted (`` `a` or `b` ``).
    #[error("governed task project mismatch: expected {expected}, received `{received}`")]
    ProjectMismatch { expected: String, received: String },
    #[error("governed task workspace mismatch: expected `{expected}`, received `{received}`")]
    WorkspaceMismatch { expected: String, received: String },
    #[error("governed task revision conflict: expected {expected}, current {current}")]
    RevisionConflict { expected: u64, current: u64 },
    #[error("governed task request id `{request_id}` was already used for task `{task_id}`")]
    IdempotencyConflict {
        request_id: GovernedRequestId,
        task_id: GovernedTaskId,
    },
    #[error("governed task request id `{request_id}` was replayed with a different payload")]
    IdempotencyPayloadConflict { request_id: GovernedRequestId },
    #[error("invalid governed task transition: {0}")]
    InvalidTransition(String),
    /// The caller presented a worker-lease generation that is not the task's
    /// current one: its lease was taken over (or it never held one after the
    /// first takeover). Fenced writes are refused outright; retrying with a
    /// fresh `expected_revision` cannot succeed, which is the point.
    #[error(
        "governed task `{task_id}` write fenced: presented lease generation {presented}, current generation {current}"
    )]
    Fenced {
        task_id: GovernedTaskId,
        presented: PresentedGeneration,
        current: u64,
    },
}

/// What a fenced caller presented, kept typed so the operator surface can tell
/// a stale worker (`Stale(n)`) from a pre-fencing client (`Missing`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentedGeneration {
    Missing,
    Stale(u64),
}

impl std::fmt::Display for PresentedGeneration {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => formatter.write_str("none"),
            Self::Stale(generation) => write!(formatter, "{generation}"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GovernedMutationReceipt {
    task_id: GovernedTaskId,
    resulting_revision: u64,
    #[serde(default)]
    request_fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct GovernedTaskLedger {
    schema_version: u32,
    #[serde(default)]
    tasks: BTreeMap<GovernedTaskId, GovernedTaskRun>,
    #[serde(default)]
    processed_requests: BTreeMap<GovernedRequestId, GovernedMutationReceipt>,
}

impl Default for GovernedTaskLedger {
    fn default() -> Self {
        Self {
            schema_version: GOVERNED_TASKS_LEGACY_SCHEMA_VERSION,
            tasks: BTreeMap::new(),
            processed_requests: BTreeMap::new(),
        }
    }
}

/// Every governed task as `GOVERNED_TASKS.json` holds it now, bypassing this
/// process's copy. Memory-candidate reconciliation compares against this under
/// the storage lock, since a direct-mode process's copy can predate a task the
/// daemon accepted since.
pub(super) fn governed_tasks_on_disk(storage: &Storage) -> Result<Vec<GovernedTaskRun>> {
    Ok(GovernedTaskLedger::load(storage)?
        .tasks
        .into_values()
        .collect())
}

impl GovernedTaskLedger {
    /// Read and re-validate the ledger on disk. Any failure is marked as a
    /// [`StoredStateError`]: the stored records are re-checked with the same
    /// validators a request goes through, and a bad record must not be
    /// reported to whichever caller happened to trigger the load as that
    /// caller's mistake (ADR-0025 rule 16).
    fn load(storage: &Storage) -> Result<Self> {
        Self::load_unmarked(storage).map_err(StoredStateError::wrap)
    }

    fn load_unmarked(storage: &Storage) -> Result<Self> {
        let ledger: Self = storage
            .read_json(GOVERNED_TASKS_FILE)
            .context("Failed to read governed task ledger")?;
        if !matches!(
            ledger.schema_version,
            GOVERNED_TASKS_LEGACY_SCHEMA_VERSION
                | GOVERNED_TASKS_SCHEMA_VERSION
                | GOVERNED_TASKS_CAPABILITY_EVIDENCE_SCHEMA_VERSION
                | GOVERNED_TASKS_ROLE_GRANT_SCHEMA_VERSION
        ) {
            anyhow::bail!(
                "Unsupported governed task ledger schema version {}",
                ledger.schema_version
            );
        }
        let required = ledger.required_schema_version();
        if ledger.schema_version < required {
            let records = if required == GOVERNED_TASKS_ROLE_GRANT_SCHEMA_VERSION {
                "role grants"
            } else if required == GOVERNED_TASKS_CAPABILITY_EVIDENCE_SCHEMA_VERSION {
                "capability evidence"
            } else {
                "worker-lease takeovers"
            };
            anyhow::bail!(
                "governed task ledger declares schema version {} but records {records}, which require version {required}",
                ledger.schema_version,
            );
        }
        ledger.validate(storage)?;
        Ok(ledger)
    }

    /// The oldest schema version able to represent this ledger: version 3 once
    /// any task records capability evidence, version 2 once any task records
    /// a worker-lease takeover, version 1 otherwise.
    fn required_schema_version(&self) -> u32 {
        if self.tasks.values().any(|task| task.role_grant.is_some()) {
            GOVERNED_TASKS_ROLE_GRANT_SCHEMA_VERSION
        } else if self
            .tasks
            .values()
            .any(|task| !task.capability_evidence.is_empty())
        {
            GOVERNED_TASKS_CAPABILITY_EVIDENCE_SCHEMA_VERSION
        } else if self.tasks.values().any(|task| task.lease_generation() > 0) {
            GOVERNED_TASKS_SCHEMA_VERSION
        } else {
            GOVERNED_TASKS_LEGACY_SCHEMA_VERSION
        }
    }

    /// Stamp the schema version this ledger needs just before it is written.
    /// Never lowers a version already on disk.
    fn stamp_schema_version(&mut self) {
        self.schema_version = self.schema_version.max(self.required_schema_version());
    }

    fn validate(&self, storage: &Storage) -> Result<()> {
        // Records are written under the folder-name id (ADR-0025 rule 1, first
        // step), so a stored task must carry exactly that id.
        let expected_project =
            AcceptedProjectIds::new(governed_project_id_for_storage(storage), None);

        for (task_id, task) in &self.tasks {
            if task_id != &task.id {
                anyhow::bail!(
                    "governed task ledger key `{task_id}` does not match record id `{}`",
                    task.id
                );
            }
            require_stored_role_grant(task)?;
        }

        let mut receipt_index = self
            .tasks
            .keys()
            .cloned()
            .map(|task_id| (task_id, BTreeMap::new()))
            .collect::<BTreeMap<_, _>>();
        for (request_id, receipt) in &self.processed_requests {
            let task = self.tasks.get(&receipt.task_id).ok_or_else(|| {
                anyhow::anyhow!(
                    "governed task receipt `{request_id}` references missing task `{}`",
                    receipt.task_id
                )
            })?;
            require_receipt_revision(receipt, task)?;
            require_request_fingerprint(&receipt.request_fingerprint).with_context(|| {
                format!("Invalid governed task receipt fingerprint for `{request_id}`")
            })?;
            let receipts = receipt_index.get_mut(&receipt.task_id).ok_or_else(|| {
                anyhow::anyhow!(
                    "governed task receipt `{request_id}` lost its validated task target"
                )
            })?;
            if receipts
                .insert(
                    receipt.resulting_revision,
                    (request_id.clone(), receipt.request_fingerprint.clone()),
                )
                .is_some()
            {
                anyhow::bail!(
                    "governed task `{}` has multiple receipts for revision {}",
                    receipt.task_id,
                    receipt.resulting_revision
                );
            }
        }

        // An empty ledger has no persisted workspace claim to validate. Keeping
        // this filesystem-independent preserves `impulse init -c <new-path>`
        // and ordinary commands that use the relative default `.impulse` path.
        if self.tasks.is_empty() {
            return Ok(());
        }

        let expected_workspace = canonical_governed_project_root(storage)?;

        for (task_id, task) in &self.tasks {
            require_project(&expected_project, &task.project_id)?;
            let stored_workspace = Path::new(&task.workspace_root);
            if !stored_workspace.is_absolute() {
                anyhow::bail!(
                    "governed task `{task_id}` workspace is not an absolute canonical path"
                );
            }
            let canonical_workspace = stored_workspace.canonicalize().with_context(|| {
                format!(
                    "Failed to canonicalize governed task `{task_id}` workspace {}",
                    stored_workspace.display()
                )
            })?;
            if canonical_workspace != expected_workspace
                || task.workspace_root != canonical_workspace.display().to_string()
            {
                return Err(GovernedTaskStateError::WorkspaceMismatch {
                    expected: expected_workspace.display().to_string(),
                    received: task.workspace_root.clone(),
                }
                .into());
            }

            let receipts = receipt_index
                .get(task_id)
                .ok_or_else(|| anyhow::anyhow!("governed task `{task_id}` has no receipt index"))?;
            let expected_count = task
                .revision
                .checked_add(1)
                .and_then(|count| usize::try_from(count).ok())
                .ok_or_else(|| {
                    anyhow::anyhow!("governed task `{task_id}` revision is too large")
                })?;
            if receipts.len() != expected_count
                || !(0..=task.revision).all(|revision| receipts.contains_key(&revision))
            {
                anyhow::bail!(
                    "governed task `{task_id}` receipt chain does not cover every revision from 0 through {}",
                    task.revision
                );
            }

            let (registration_request_id, stored_registration_fingerprint) =
                receipts.get(&0).ok_or_else(|| {
                    anyhow::anyhow!("governed task `{task_id}` has no registration receipt")
                })?;
            let registration = stored_registration(task, registration_request_id.clone())?;
            registration.validate()?;
            let expected_registration_fingerprint = fingerprint_request(&registration)
                .context("Failed to recompute governed task registration fingerprint")?;
            if stored_registration_fingerprint != &expected_registration_fingerprint {
                anyhow::bail!(
                    "governed task `{task_id}` registration receipt fingerprint does not match its immutable task record"
                );
            }

            let mutation_fingerprints = validate_task_history(task)
                .with_context(|| format!("Invalid governed task history for `{task_id}`"))?;
            for (revision, expected_fingerprint) in mutation_fingerprints {
                let (_, stored_fingerprint) = receipts.get(&revision).ok_or_else(|| {
                    anyhow::anyhow!(
                        "governed task `{task_id}` has no receipt for mutation revision {revision}"
                    )
                })?;
                if stored_fingerprint != &expected_fingerprint {
                    anyhow::bail!(
                        "governed task `{task_id}` receipt fingerprint at revision {revision} does not match its lifecycle history"
                    );
                }
            }
        }
        Ok(())
    }
}

fn stored_registration(
    task: &GovernedTaskRun,
    request_id: GovernedRequestId,
) -> Result<GovernedTaskRegistration> {
    Ok(GovernedTaskRegistration {
        request_id,
        task_id: task.id.clone(),
        project_id: task.project_id.clone(),
        workspace_root: task.workspace_root.clone(),
        task: task.task.clone(),
        acceptance_criteria: task.acceptance_criteria.clone(),
        approval_policy: task.approval_policy,
        world_scope: task.world_scope,
        verification_profile: task.verification_profile,
        role_assignment: task.role_assignment.clone(),
        role_compatibility: task.role_compatibility.clone(),
        runtime_id: task.runtime_id.clone(),
        agent_id: task.agent_id.clone(),
        session_id: task.session_id.clone(),
        initial_subject_revision: task.initial_subject_revision.clone(),
    })
}

impl State {
    pub(super) fn load_governed_task_ledger(
        storage: &Storage,
    ) -> Result<std::sync::Mutex<GovernedTaskLedger>> {
        Ok(std::sync::Mutex::new(GovernedTaskLedger::load(storage)?))
    }

    pub fn register_governed_task(
        &self,
        mut registration: GovernedTaskRegistration,
    ) -> Result<GovernedTaskRun> {
        registration.validate()?;
        // Either project id is accepted; the record is stored under the
        // folder-name id, and normalizing before fingerprinting makes a retry
        // that names the project the other way an idempotent replay.
        registration.project_id = self.resolve_project_id(&registration.project_id)?;
        registration.workspace_root =
            self.canonical_governed_workspace(&registration.workspace_root)?;
        let request_fingerprint = fingerprint_request(&registration)
            .context("Failed to fingerprint governed task registration")?;

        let mut ledger = self
            .governed_tasks
            .lock()
            .map_err(|error| anyhow::anyhow!("governed task ledger lock poisoned: {error}"))?;
        if let Some(receipt) = ledger.processed_requests.get(&registration.request_id) {
            require_idempotent_fingerprint(
                &registration.request_id,
                receipt,
                request_fingerprint.as_str(),
            )?;
            let task = ledger.tasks.get(&receipt.task_id).cloned().ok_or_else(|| {
                anyhow::anyhow!(
                    "governed task receipt references missing task `{}`",
                    receipt.task_id
                )
            })?;
            require_receipt_revision(receipt, &task)?;
            return Ok(task);
        }

        if ledger.tasks.contains_key(&registration.task_id) {
            return Err(GovernedTaskStateError::AlreadyExists(registration.task_id).into());
        }

        // Resolved once, here, and never again for this task (ADR-0025 rules
        // 12 and 13). A replay above returns the grant recorded the first
        // time, even if the policy has changed since.
        let role_grant = match &registration.role_assignment {
            Some(assignment) => {
                Some(self.resolve_role_grant(assignment, registration.verification_profile)?)
            }
            None => None,
        };

        let now = impulse_ops::now_rfc3339();
        let task_id = registration.task_id;
        let system_actor = GovernedActor {
            kind: GovernedActorKind::System,
            id: "impulse-daemon".to_string(),
        };
        let event = new_event(
            0,
            GovernedTaskEventKind::Registered,
            system_actor,
            "governed task registered before runtime launch".to_string(),
            &now,
        );
        let task = GovernedTaskRun {
            id: task_id.clone(),
            revision: 0,
            project_id: registration.project_id,
            workspace_root: registration.workspace_root,
            task: registration.task,
            acceptance_criteria: registration.acceptance_criteria,
            approval_policy: registration.approval_policy,
            world_scope: registration.world_scope,
            verification_profile: registration.verification_profile,
            role_assignment: registration.role_assignment,
            role_compatibility: registration.role_compatibility,
            runtime_id: registration.runtime_id,
            agent_id: registration.agent_id,
            session_id: registration.session_id,
            initial_subject_revision: registration.initial_subject_revision,
            staged_worktree: None,
            promotions: Vec::new(),
            capability_evidence: Vec::new(),
            role_grant,
            execution_state: GovernedExecutionState::Registered,
            exit_kind: Default::default(),
            review_state: GovernedReviewState::AwaitingClaim,
            claims: Vec::new(),
            verifications: Vec::new(),
            supervisor_verdicts: Vec::new(),
            operator_decisions: Vec::new(),
            events: vec![event],
            created_at: now.clone(),
            updated_at: now,
        };

        let mut candidate = ledger.clone();
        candidate.tasks.insert(task_id.clone(), task.clone());
        candidate.processed_requests.insert(
            registration.request_id,
            GovernedMutationReceipt {
                task_id,
                resulting_revision: 0,
                request_fingerprint,
            },
        );
        candidate.stamp_schema_version();
        self.storage()
            .write_private_json(GOVERNED_TASKS_FILE, &candidate)
            .context("Failed to persist governed task registration")?;
        *ledger = candidate;
        Ok(task)
    }

    /// Apply a mutation whose operator provenance is only *declared*.
    ///
    /// Every caller that is not the daemon's socket boundary uses this: direct
    /// CLI mode, in-process callers, and tests. The socket boundary uses
    /// [`State::mutate_governed_task_authenticated`] so an approval that
    /// arrived on an operator-class connection is recorded as such (ADR-0018).
    pub fn mutate_governed_task(
        &self,
        request: GovernedTaskMutationRequest,
    ) -> Result<GovernedTaskRun> {
        self.mutate_governed_task_authenticated(request, OperatorAuthentication::Declared)
    }

    /// Apply a mutation, stamping `operator_authentication` onto any operator
    /// decision it records.
    ///
    /// `operator_authentication` is derived by the daemon from the connection
    /// the request arrived on. It is never read from the request payload:
    /// [`OperatorDecisionInput`] has no such field precisely so a client cannot
    /// assert its own provenance.
    pub fn mutate_governed_task_authenticated(
        &self,
        mut request: GovernedTaskMutationRequest,
        operator_authentication: OperatorAuthentication,
    ) -> Result<GovernedTaskRun> {
        // Normalized before fingerprinting, as in registration.
        let expected_project = self.accepted_project_ids();
        request.project_id = require_project(&expected_project, &request.project_id)?;
        let request_fingerprint = fingerprint_mutation_operation(&request)
            .context("Failed to fingerprint governed task mutation")?;
        let mut ledger = self
            .governed_tasks
            .lock()
            .map_err(|error| anyhow::anyhow!("governed task ledger lock poisoned: {error}"))?;

        if let Some(receipt) = ledger.processed_requests.get(&request.request_id) {
            if receipt.task_id != request.task_id {
                return Err(GovernedTaskStateError::IdempotencyConflict {
                    request_id: request.request_id,
                    task_id: receipt.task_id.clone(),
                }
                .into());
            }
            require_idempotent_fingerprint(
                &request.request_id,
                receipt,
                request_fingerprint.as_str(),
            )?;
            let task = ledger
                .tasks
                .get(&request.task_id)
                .cloned()
                .ok_or(GovernedTaskStateError::NotFound(request.task_id))?;
            require_receipt_revision(receipt, &task)?;
            drop(ledger);
            self.ensure_accepted_run_memory_candidate(&task)?;
            return Ok(task);
        }

        let current = ledger
            .tasks
            .get(&request.task_id)
            .cloned()
            .ok_or_else(|| GovernedTaskStateError::NotFound(request.task_id.clone()))?;
        require_project(&expected_project, &current.project_id)?;
        // Fencing runs before the revision check on purpose: a stale worker
        // that re-reads the task gets a fresh revision, and it must hear
        // `Fenced`, not a `RevisionConflict` that invites another retry. The
        // generation is not a secret (it is the count of takeover events any
        // client can read), so this stops an honest but delayed worker; it is
        // not authorization.
        require_current_lease_generation(&current, &request.mutation, request.fencing_generation)?;
        if current.revision != request.expected_revision {
            return Err(GovernedTaskStateError::RevisionConflict {
                expected: request.expected_revision,
                current: current.revision,
            }
            .into());
        }

        // An answered cancel of an already-terminal run succeeds and changes
        // nothing: no new event, no revision bump, and the recorded exit kind
        // stays whatever was written first. A later natural exit still fails
        // below, so the runner cannot overwrite a cancel the operator was told
        // about.
        if let GovernedTaskMutation::MarkRuntimeExited {
            actor,
            reason,
            exit_kind: GovernedExitKind::OperatorCancelled,
        } = &request.mutation
        {
            if matches!(
                current.execution_state,
                GovernedExecutionState::RuntimeExited | GovernedExecutionState::LaunchFailed
            ) {
                require_actor(actor, GovernedActorKind::System)?;
                if let Some(reason) = reason.as_deref() {
                    require_text("runtime exit reason", reason)?;
                }
                return Ok(current);
            }
        }

        let next_revision = current.revision.checked_add(1).ok_or_else(|| {
            GovernedTaskStateError::InvalidTransition(
                "governed task revision exhausted u64".to_string(),
            )
        })?;
        let mut updated = current;
        let now = impulse_ops::now_rfc3339();
        apply_mutation(
            &mut updated,
            request.mutation,
            next_revision,
            MutationContext::live(&now, operator_authentication),
        )?;
        updated.revision = next_revision;
        updated.updated_at = now;
        if let Some(event) = updated.events.last_mut() {
            event.revision = updated.revision;
        }

        let mut candidate = ledger.clone();
        candidate.tasks.insert(updated.id.clone(), updated.clone());
        candidate.processed_requests.insert(
            request.request_id,
            GovernedMutationReceipt {
                task_id: updated.id.clone(),
                resulting_revision: updated.revision,
                request_fingerprint,
            },
        );
        candidate.stamp_schema_version();
        self.storage()
            .write_private_json(GOVERNED_TASKS_FILE, &candidate)
            .context("Failed to persist governed task mutation")?;
        *ledger = candidate;
        drop(ledger);
        self.ensure_accepted_run_memory_candidate(&updated)?;
        Ok(updated)
    }

    /// Check whether a producer request is a replay before any external work.
    /// A request id already owned by another task is rejected immediately.
    pub(crate) fn governed_producer_request_is_replay(
        &self,
        request_id: &GovernedRequestId,
        task_id: &GovernedTaskId,
    ) -> Result<bool> {
        let ledger = self
            .governed_tasks
            .lock()
            .map_err(|error| anyhow::anyhow!("governed task ledger lock poisoned: {error}"))?;
        let Some(receipt) = ledger.processed_requests.get(request_id) else {
            return Ok(false);
        };
        if &receipt.task_id != task_id {
            return Err(GovernedTaskStateError::IdempotencyConflict {
                request_id: request_id.clone(),
                task_id: receipt.task_id.clone(),
            }
            .into());
        }
        Ok(true)
    }

    pub fn get_governed_task(
        &self,
        project_id: &str,
        task_id: &GovernedTaskId,
    ) -> Result<Option<GovernedTaskRun>> {
        self.resolve_project_id(project_id)?;
        let ledger = self
            .governed_tasks
            .lock()
            .map_err(|error| anyhow::anyhow!("governed task ledger lock poisoned: {error}"))?;
        Ok(ledger.tasks.get(task_id).cloned())
    }

    pub fn list_governed_tasks(&self, project_id: &str) -> Result<Vec<GovernedTaskRun>> {
        self.resolve_project_id(project_id)?;
        let ledger = self
            .governed_tasks
            .lock()
            .map_err(|error| anyhow::anyhow!("governed task ledger lock poisoned: {error}"))?;
        let mut tasks = ledger.tasks.values().cloned().collect::<Vec<_>>();
        tasks.sort_by(impulse_ops::task_listing::listing_order);
        Ok(tasks)
    }

    /// One page of the project's governed tasks, in the same order as
    /// [`Self::list_governed_tasks`] (ADR-0025 rule 17). Pages under the
    /// ledger lock and clones only the tasks on the page.
    pub fn list_governed_tasks_page(
        &self,
        request: &impulse_ops::task_listing::ListGovernedTasksPageRequest,
    ) -> Result<impulse_ops::task_listing::GovernedTaskPage> {
        // Either id is accepted; the page echoes the storage id, like every
        // other governed response.
        let project_id = self.resolve_project_id(&request.project_id)?;
        let ledger = self
            .governed_tasks
            .lock()
            .map_err(|error| anyhow::anyhow!("governed task ledger lock poisoned: {error}"))?;
        Ok(impulse_ops::task_listing::page_governed_tasks(
            &project_id,
            ledger.tasks.values(),
            request,
        )?)
    }

    pub(super) fn all_governed_tasks(&self) -> Result<Vec<GovernedTaskRun>> {
        let ledger = self
            .governed_tasks
            .lock()
            .map_err(|error| anyhow::anyhow!("governed task ledger lock poisoned: {error}"))?;
        Ok(ledger.tasks.values().cloned().collect())
    }

    /// The folder-name project id: the id records are stored under, and the
    /// one clients send today. See [`State::accepted_project_ids`].
    pub(crate) fn governed_project_id(&self) -> String {
        governed_project_id_for_storage(self.storage())
    }

    /// The ids a request may name this project by: the folder-name id and,
    /// when `.impulse/project.json` exists, the minted `ProjectId`
    /// (ADR-0025 rule 1). Records are still written under the folder-name id.
    pub(crate) fn accepted_project_ids(&self) -> AcceptedProjectIds {
        AcceptedProjectIds::new(
            self.governed_project_id(),
            self.project_identity()
                .map(|identity| identity.project_id().clone()),
        )
    }

    /// Map a request's project id, by either accepted value, to the id records
    /// are stored under, or refuse it with a [`GovernedTaskStateError::ProjectMismatch`]
    /// that names every accepted value.
    pub(crate) fn resolve_project_id(&self, received: &str) -> Result<String> {
        require_project(&self.accepted_project_ids(), received)
    }

    /// The canonical project root: the directory holding `.impulse`.
    pub(crate) fn canonical_project_root(&self) -> Result<PathBuf> {
        canonical_governed_project_root(self.storage())
    }

    fn canonical_governed_workspace(&self, received: &str) -> Result<String> {
        let expected = canonical_governed_project_root(self.storage())?;
        let received_path = Path::new(received)
            .canonicalize()
            .with_context(|| format!("Failed to canonicalize governed workspace {received}"))?;
        if expected != received_path {
            return Err(GovernedTaskStateError::WorkspaceMismatch {
                expected: expected.display().to_string(),
                received: received_path.display().to_string(),
            }
            .into());
        }
        Ok(received_path.display().to_string())
    }
}

fn governed_project_root(storage: &Storage) -> &Path {
    match storage.base_path().parent() {
        Some(parent) if parent.as_os_str().is_empty() => Path::new("."),
        Some(parent) => parent,
        None if storage.base_path().is_absolute() => storage.base_path(),
        None => Path::new("."),
    }
}

fn canonical_governed_project_root(storage: &Storage) -> Result<PathBuf> {
    let root = governed_project_root(storage);
    root.canonicalize().with_context(|| {
        format!(
            "Failed to canonicalize governed task ledger project root {}",
            root.display()
        )
    })
}

fn governed_project_id_for_storage(storage: &Storage) -> String {
    let canonical_root = canonical_governed_project_root(storage).ok();
    let root = canonical_root
        .as_deref()
        .unwrap_or_else(|| governed_project_root(storage));
    let name = root
        .file_name()
        .map(|segment| segment.to_string_lossy().to_string())
        .unwrap_or_else(|| "impulse-project".to_string());
    impulse_ops::sanitize_id(&name)
}

fn validate_task_history(task: &GovernedTaskRun) -> Result<BTreeMap<u64, String>> {
    require_rfc3339("governed task created_at", &task.created_at)?;
    require_rfc3339("governed task updated_at", &task.updated_at)?;
    if task.events.is_empty() || task.events.len() > MAX_GOVERNED_EVENTS {
        anyhow::bail!(
            "governed task event history must contain between 1 and {MAX_GOVERNED_EVENTS} records"
        );
    }
    for (label, len) in [
        ("worker claims", task.claims.len()),
        ("verification records", task.verifications.len()),
        ("supervisor verdicts", task.supervisor_verdicts.len()),
        ("operator decisions", task.operator_decisions.len()),
        ("governed promotions", task.promotions.len()),
        (
            "capability evidence records",
            task.capability_evidence.len(),
        ),
    ] {
        if len > MAX_GOVERNED_RECORDS_PER_KIND {
            anyhow::bail!("{label} exceeds its limit of {MAX_GOVERNED_RECORDS_PER_KIND}");
        }
    }
    let expected_events = task
        .revision
        .checked_add(1)
        .and_then(|count| usize::try_from(count).ok())
        .ok_or_else(|| anyhow::anyhow!("governed task revision cannot fit in memory"))?;
    if task.events.len() != expected_events {
        anyhow::bail!(
            "governed task revision {} requires {} contiguous events, found {}",
            task.revision,
            expected_events,
            task.events.len()
        );
    }

    let first = &task.events[0];
    if first.revision != 0 || first.kind != GovernedTaskEventKind::Registered {
        anyhow::bail!("governed task event zero must be the registration event");
    }
    require_actor(&first.actor, GovernedActorKind::System)?;
    require_text("governed task event detail", &first.detail)?;
    require_rfc3339("governed task event timestamp", &first.created_at)?;
    if task.created_at != first.created_at {
        anyhow::bail!("governed task creation timestamp must match its registration event");
    }

    let mut seen_ids = BTreeSet::new();
    if !seen_ids.insert(first.id.clone()) {
        anyhow::bail!("duplicate governed record id `{}`", first.id);
    }
    let mut claim_index = 0usize;
    let mut verification_index = 0usize;
    let mut supervisor_index = 0usize;
    let mut operator_index = 0usize;
    let mut promotion_index = 0usize;
    let mut evidence_index = 0usize;
    let mut staged_events = 0usize;
    let mut mutation_fingerprints = BTreeMap::new();
    let mut projection = task.clone();
    projection.revision = 0;
    projection.execution_state = GovernedExecutionState::Registered;
    projection.exit_kind = GovernedExitKind::Natural;
    projection.review_state = GovernedReviewState::AwaitingClaim;
    projection.claims.clear();
    projection.verifications.clear();
    projection.supervisor_verdicts.clear();
    projection.operator_decisions.clear();
    projection.promotions.clear();
    projection.capability_evidence.clear();
    projection.staged_worktree = None;
    projection.events.clear();

    for (index, event) in task.events.iter().enumerate().skip(1) {
        let expected_revision = u64::try_from(index)
            .map_err(|_| anyhow::anyhow!("governed task event index cannot fit in u64"))?;
        if event.revision != expected_revision {
            anyhow::bail!(
                "governed task event revision {} is not contiguous at index {index}",
                event.revision
            );
        }
        require_text("governed task event detail", &event.detail)?;
        require_rfc3339("governed task event timestamp", &event.created_at)?;
        if !seen_ids.insert(event.id.clone()) {
            anyhow::bail!("duplicate governed record id `{}`", event.id);
        }
        let based_on_revision = event
            .revision
            .checked_sub(1)
            .ok_or_else(|| anyhow::anyhow!("non-registration event has revision zero"))?;
        projection.revision = based_on_revision;

        // Replaying an operator decision must reproduce the provenance the
        // daemon originally stamped, not re-derive it: the replayed projection
        // is compared against stored truth.
        let mut replay_operator_authentication = OperatorAuthentication::Declared;
        let (mutation, fingerprint_input_mutation) = match event.kind {
            GovernedTaskEventKind::Registered => {
                anyhow::bail!("registration event may appear only at revision zero")
            }
            GovernedTaskEventKind::StagedWorktreeMaterialized => {
                let staged = task.staged_worktree.as_ref().ok_or_else(|| {
                    anyhow::anyhow!("staged worktree event has no corresponding staged record")
                })?;
                validate_record_link(
                    &staged.id,
                    &staged.actor,
                    staged.based_on_revision,
                    &staged.materialized_at,
                    event,
                    &mut seen_ids,
                )?;
                staged_events += 1;
                let mutation = GovernedTaskMutation::MaterializeStagedWorktree {
                    staged: StagedWorktreeInput {
                        actor: staged.actor.clone(),
                        root: staged.root.clone(),
                        initial_subject_revision: staged.initial_subject_revision.clone(),
                        shared_config_digest: staged.shared_config_digest.clone(),
                    },
                };
                (mutation.clone(), mutation)
            }
            GovernedTaskEventKind::StagedWorktreeDiscarded => {
                if task.staged_worktree.is_none() {
                    anyhow::bail!("staged worktree discard event has no staged record");
                }
                staged_events += 1;
                let mutation = GovernedTaskMutation::DiscardStagedWorktree {
                    actor: event.actor.clone(),
                    reason: event.detail.clone(),
                };
                (mutation.clone(), mutation)
            }
            GovernedTaskEventKind::PromotionRecorded => {
                let promotion = task.promotions.get(promotion_index).ok_or_else(|| {
                    anyhow::anyhow!("promotion event has no corresponding promotion record")
                })?;
                validate_record_link(
                    &promotion.id,
                    &promotion.actor,
                    promotion.based_on_revision,
                    &promotion.recorded_at,
                    event,
                    &mut seen_ids,
                )?;
                promotion_index += 1;
                let mutation = GovernedTaskMutation::RecordPromotion {
                    promotion: GovernedPromotionInput {
                        actor: promotion.actor.clone(),
                        accepted_revision: promotion.accepted_revision.clone(),
                        initial_subject_revision: promotion.initial_subject_revision.clone(),
                        outcome: promotion.outcome.clone(),
                    },
                };
                (mutation.clone(), mutation)
            }
            GovernedTaskEventKind::Running => {
                let mutation = GovernedTaskMutation::MarkRunning {
                    actor: event.actor.clone(),
                };
                (mutation.clone(), mutation)
            }
            GovernedTaskEventKind::LaunchFailed => {
                let mutation = GovernedTaskMutation::MarkLaunchFailed {
                    actor: event.actor.clone(),
                    reason: event.detail.clone(),
                };
                (mutation.clone(), mutation)
            }
            GovernedTaskEventKind::RuntimeExited => {
                // The exit kind lives on the run record. A ledger that predates
                // the field deserializes it as `Natural`, and replay must not
                // re-read the free-text reason as a cancel.
                let mutation = GovernedTaskMutation::MarkRuntimeExited {
                    actor: event.actor.clone(),
                    reason: Some(event.detail.clone()),
                    exit_kind: task.exit_kind,
                };
                (mutation.clone(), mutation)
            }
            GovernedTaskEventKind::ClaimSubmitted | GovernedTaskEventKind::LoopTripped => {
                let claim = task.claims.get(claim_index).ok_or_else(|| {
                    anyhow::anyhow!("claim event has no corresponding worker claim")
                })?;
                validate_record_link(
                    &claim.id,
                    &claim.actor,
                    claim.based_on_revision,
                    &claim.submitted_at,
                    event,
                    &mut seen_ids,
                )?;
                claim_index += 1;
                let mutation = GovernedTaskMutation::SubmitClaim {
                    claim: WorkerCompletionClaimInput {
                        actor: claim.actor.clone(),
                        summary: claim.summary.clone(),
                        subject_revision: claim.subject_revision.clone(),
                        artifact_ids: claim.artifact_ids.clone(),
                        diff_ref: claim.diff_ref.clone(),
                    },
                };
                (mutation.clone(), mutation)
            }
            GovernedTaskEventKind::VerificationRecorded => {
                let verification = task.verifications.get(verification_index).ok_or_else(|| {
                    anyhow::anyhow!("verification event has no corresponding verification record")
                })?;
                validate_record_link(
                    &verification.id,
                    &verification.actor,
                    verification.based_on_revision,
                    &verification.recorded_at,
                    event,
                    &mut seen_ids,
                )?;
                let stored_claim =
                    task.claims
                        .get(claim_index.saturating_sub(1))
                        .ok_or_else(|| {
                            anyhow::anyhow!("verification record has no preceding worker claim")
                        })?;
                if verification.claim_id != stored_claim.id {
                    anyhow::bail!(
                        "verification record does not reference the current worker claim"
                    );
                }
                let replay_claim_id = projection
                    .latest_claim()
                    .ok_or_else(|| anyhow::anyhow!("replayed verification has no worker claim"))?
                    .id
                    .clone();
                verification_index += 1;
                let fingerprint_input = GovernedVerificationInput {
                    actor: verification.actor.clone(),
                    claim_id: stored_claim.id.clone(),
                    subject_revision: verification.subject_revision.clone(),
                    policy: verification.policy.clone(),
                    outcome: verification.outcome,
                    commands: verification.commands.clone(),
                    artifact_ids: verification.artifact_ids.clone(),
                    notes: verification.notes.clone(),
                };
                let mut replay_input = fingerprint_input.clone();
                replay_input.claim_id = replay_claim_id;
                (
                    GovernedTaskMutation::RecordVerification {
                        verification: replay_input,
                    },
                    GovernedTaskMutation::RecordVerification {
                        verification: fingerprint_input,
                    },
                )
            }
            GovernedTaskEventKind::SupervisorVerdictRecorded => {
                let verdict = task
                    .supervisor_verdicts
                    .get(supervisor_index)
                    .ok_or_else(|| {
                        anyhow::anyhow!("supervisor event has no corresponding supervisor verdict")
                    })?;
                validate_record_link(
                    &verdict.id,
                    &verdict.actor,
                    verdict.based_on_revision,
                    &verdict.decided_at,
                    event,
                    &mut seen_ids,
                )?;
                let stored_verification = task
                    .verifications
                    .get(verification_index.saturating_sub(1))
                    .ok_or_else(|| {
                        anyhow::anyhow!("supervisor verdict has no preceding verification")
                    })?;
                if verdict.verification_id != stored_verification.id {
                    anyhow::bail!("supervisor verdict does not reference current verification");
                }
                let replay_verification_id = projection
                    .latest_verification()
                    .ok_or_else(|| {
                        anyhow::anyhow!("replayed supervisor verdict has no verification")
                    })?
                    .id
                    .clone();
                supervisor_index += 1;
                let fingerprint_input = SupervisorVerdictInput {
                    actor: verdict.actor.clone(),
                    verification_id: stored_verification.id.clone(),
                    verdict: verdict.verdict,
                    rationale: verdict.rationale.clone(),
                };
                let mut replay_input = fingerprint_input.clone();
                replay_input.verification_id = replay_verification_id;
                (
                    GovernedTaskMutation::RecordSupervisorVerdict {
                        verdict: replay_input,
                    },
                    GovernedTaskMutation::RecordSupervisorVerdict {
                        verdict: fingerprint_input,
                    },
                )
            }
            GovernedTaskEventKind::OperatorDecisionRecorded => {
                let decision = task.operator_decisions.get(operator_index).ok_or_else(|| {
                    anyhow::anyhow!("operator event has no corresponding operator decision")
                })?;
                validate_record_link(
                    &decision.id,
                    &decision.actor,
                    decision.based_on_revision,
                    &decision.decided_at,
                    event,
                    &mut seen_ids,
                )?;
                let stored_verdict = task
                    .supervisor_verdicts
                    .get(supervisor_index.saturating_sub(1))
                    .ok_or_else(|| {
                        anyhow::anyhow!("operator decision has no preceding supervisor verdict")
                    })?;
                if decision.supervisor_verdict_id != stored_verdict.id {
                    anyhow::bail!(
                        "operator decision does not reference current supervisor verdict"
                    );
                }
                let replay_verdict_id = projection
                    .latest_supervisor_verdict()
                    .ok_or_else(|| {
                        anyhow::anyhow!("replayed operator decision has no supervisor verdict")
                    })?
                    .id
                    .clone();
                operator_index += 1;
                replay_operator_authentication = decision.authentication;
                let fingerprint_input = OperatorDecisionInput {
                    actor: decision.actor.clone(),
                    supervisor_verdict_id: stored_verdict.id.clone(),
                    decision: decision.decision,
                    rationale: decision.rationale.clone(),
                };
                let mut replay_input = fingerprint_input.clone();
                replay_input.supervisor_verdict_id = replay_verdict_id;
                (
                    GovernedTaskMutation::RecordOperatorDecision {
                        decision: replay_input,
                    },
                    GovernedTaskMutation::RecordOperatorDecision {
                        decision: fingerprint_input,
                    },
                )
            }
            GovernedTaskEventKind::ProducerReservationInterrupted => {
                let mutation = GovernedTaskMutation::NoteProducerReservationInterrupted {
                    actor: event.actor.clone(),
                    reason: event.detail.clone(),
                };
                (mutation.clone(), mutation)
            }
            GovernedTaskEventKind::WorkerTakenOver => {
                let mutation = GovernedTaskMutation::TakeOverWorker {
                    actor: event.actor.clone(),
                    reason: event.detail.clone(),
                };
                (mutation.clone(), mutation)
            }
            GovernedTaskEventKind::CapabilityEvidenceRecorded
            | GovernedTaskEventKind::CapabilityDowngraded => {
                let record = task
                    .capability_evidence
                    .get(evidence_index)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "capability evidence event has no corresponding evidence record"
                        )
                    })?;
                validate_record_link(
                    &record.id,
                    &record.actor,
                    record.based_on_revision,
                    &record.recorded_at,
                    event,
                    &mut seen_ids,
                )?;
                evidence_index += 1;
                let mutation = GovernedTaskMutation::RecordCapabilityEvidence {
                    actor: record.actor.clone(),
                    evidence: record.evidence.clone(),
                };
                (mutation.clone(), mutation)
            }
        };
        let fingerprint =
            fingerprint_mutation(&task.project_id, &task.id, &fingerprint_input_mutation)
                .with_context(|| {
                    format!(
                        "Failed to recompute governed task mutation fingerprint at revision {}",
                        event.revision
                    )
                })?;
        if mutation_fingerprints
            .insert(event.revision, fingerprint)
            .is_some()
        {
            anyhow::bail!(
                "governed task contains duplicate mutation revision {}",
                event.revision
            );
        }
        // Replay uses the event's own recorded timestamp as its clock, so every
        // clock-derived decision (the ADR-0019 loop contract) and every stored
        // timestamp reproduce exactly instead of drifting with wall time.
        let replay_claim = matches!(
            event.kind,
            GovernedTaskEventKind::ClaimSubmitted | GovernedTaskEventKind::LoopTripped
        )
        .then(|| {
            task.claims
                .get(claim_index.saturating_sub(1))
                .map(|stored| ReplayedClaimEvidence {
                    digest: stored.loop_report_digest.as_deref(),
                    version: stored.loop_report_version,
                    tripped: event.kind == GovernedTaskEventKind::LoopTripped,
                })
        })
        .flatten();
        apply_mutation(
            &mut projection,
            mutation,
            event.revision,
            MutationContext {
                now: &event.created_at,
                operator_authentication: replay_operator_authentication,
                replay_claim,
                is_replay: true,
            },
        )
        .with_context(|| {
            format!(
                "governed task event {:?} at revision {} cannot be replayed",
                event.kind, event.revision
            )
        })?;
        let replayed_kind = projection
            .events
            .last()
            .map(|replayed| replayed.kind)
            .ok_or_else(|| anyhow::anyhow!("replayed governed task mutation emitted no event"))?;
        if replayed_kind != event.kind {
            anyhow::bail!(
                "governed task event at revision {} replays as {replayed_kind:?}, not {:?}",
                event.revision,
                event.kind
            );
        }
        if matches!(
            event.kind,
            GovernedTaskEventKind::ClaimSubmitted | GovernedTaskEventKind::LoopTripped
        ) {
            let stored = task
                .claims
                .get(claim_index.saturating_sub(1))
                .ok_or_else(|| anyhow::anyhow!("claim event lost its stored claim"))?;
            let replayed = projection
                .latest_claim()
                .ok_or_else(|| anyhow::anyhow!("replayed claim event produced no claim"))?;
            require_replayed_loop_evidence(event.revision, stored, replayed)?;
        }
        projection.revision = event.revision;
    }

    if claim_index != task.claims.len()
        || verification_index != task.verifications.len()
        || supervisor_index != task.supervisor_verdicts.len()
        || operator_index != task.operator_decisions.len()
        || promotion_index != task.promotions.len()
        || evidence_index != task.capability_evidence.len()
        || (task.staged_worktree.is_some() && staged_events == 0)
    {
        anyhow::bail!("governed task contains records without matching lifecycle events");
    }
    if projection.execution_state != task.execution_state
        || projection.exit_kind != task.exit_kind
        || projection.review_state != task.review_state
    {
        anyhow::bail!(
            "governed task materialized state does not match its replayed lifecycle history"
        );
    }
    if !staged_worktrees_match(
        projection.staged_worktree.as_ref(),
        task.staged_worktree.as_ref(),
    ) {
        anyhow::bail!(
            "governed task staged worktree does not match its replayed lifecycle history"
        );
    }
    if projection.promotions.len() != task.promotions.len()
        || projection
            .promotions
            .iter()
            .zip(task.promotions.iter())
            .any(|(replayed, stored)| {
                replayed.accepted_revision != stored.accepted_revision
                    || replayed.initial_subject_revision != stored.initial_subject_revision
                    || replayed.outcome != stored.outcome
            })
    {
        anyhow::bail!("governed task promotions do not match their replayed lifecycle history");
    }
    // The evidence is replayed verbatim; what it lowered and whether it
    // escalated are re-derived and must match what was stored.
    if projection.capability_evidence.len() != task.capability_evidence.len()
        || projection
            .capability_evidence
            .iter()
            .zip(task.capability_evidence.iter())
            .any(|(replayed, stored)| {
                replayed.evidence != stored.evidence
                    || replayed.lowered != stored.lowered
                    || replayed.escalated != stored.escalated
                    || replayed.recorded_at != stored.recorded_at
            })
    {
        anyhow::bail!(
            "governed task capability evidence does not match its replayed lifecycle history"
        );
    }
    Ok(mutation_fingerprints)
}

/// Structural comparison that ignores the freshly generated record id but holds
/// every daemon-observed field, including the timestamp, which replay
/// reproduces exactly because it replays on the event's own clock.
fn staged_worktrees_match(
    replayed: Option<&StagedWorktree>,
    stored: Option<&StagedWorktree>,
) -> bool {
    match (replayed, stored) {
        (None, None) => true,
        (Some(replayed), Some(stored)) => {
            replayed.root == stored.root
                && replayed.initial_subject_revision == stored.initial_subject_revision
                && replayed.shared_config_digest == stored.shared_config_digest
                && replayed.status == stored.status
                && replayed.materialized_at == stored.materialized_at
                && replayed.based_on_revision == stored.based_on_revision
        }
        _ => false,
    }
}

fn validate_record_link(
    id: &GovernedRecordId,
    actor: &GovernedActor,
    based_on_revision: u64,
    timestamp: &str,
    event: &GovernedTaskEvent,
    seen_ids: &mut BTreeSet<GovernedRecordId>,
) -> Result<()> {
    if based_on_revision.checked_add(1) != Some(event.revision) {
        anyhow::bail!(
            "governed record `{id}` is not based on the revision immediately before its event"
        );
    }
    if actor != &event.actor {
        anyhow::bail!("governed record `{id}` actor does not match its lifecycle event");
    }
    require_rfc3339("governed record timestamp", timestamp)?;
    if !seen_ids.insert(id.clone()) {
        anyhow::bail!("duplicate governed record id `{id}`");
    }
    Ok(())
}

fn require_rfc3339(label: &str, value: &str) -> Result<()> {
    chrono::DateTime::parse_from_rfc3339(value)
        .with_context(|| format!("{label} must be a valid RFC 3339 timestamp"))?;
    Ok(())
}

fn require_request_fingerprint(value: &str) -> Result<()> {
    let Some(hex) = value.strip_prefix("sha256-v1:") else {
        anyhow::bail!("request fingerprint must use sha256-v1:<hex> format");
    };
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        anyhow::bail!("request fingerprint must contain 64 lowercase hexadecimal characters");
    }
    Ok(())
}

/// Refuse a claim, verification or promotion that does not carry the task's
/// current worker-lease generation (blueprint 2.1 change #2).
///
/// `None` is admitted only while the generation is still zero, i.e. before the
/// lease was ever taken over, so clients written before fencing keep working on
/// tasks that never needed it. Every other mutation kind is daemon- or
/// operator-authored and is already serialized by `expected_revision`.
pub(crate) fn require_current_lease_generation(
    task: &GovernedTaskRun,
    mutation: &GovernedTaskMutation,
    presented: Option<u64>,
) -> Result<()> {
    if !matches!(
        mutation,
        GovernedTaskMutation::SubmitClaim { .. }
            | GovernedTaskMutation::RecordVerification { .. }
            | GovernedTaskMutation::RecordPromotion { .. }
    ) {
        return Ok(());
    }
    let current = task.lease_generation();
    let presented = match presented {
        Some(generation) if generation == current => return Ok(()),
        None if current == 0 => return Ok(()),
        Some(generation) => PresentedGeneration::Stale(generation),
        None => PresentedGeneration::Missing,
    };
    Err(GovernedTaskStateError::Fenced {
        task_id: task.id.clone(),
        presented,
        current,
    }
    .into())
}

/// Accept `received` if it names this project by any accepted id, returning
/// the id records are stored under.
fn require_project(expected: &AcceptedProjectIds, received: &str) -> Result<String> {
    match expected.resolve(received) {
        Some(storage_id) => Ok(storage_id.to_string()),
        None => Err(GovernedTaskStateError::ProjectMismatch {
            expected: expected.to_string(),
            received: received.to_string(),
        }
        .into()),
    }
}

fn fingerprint_request<T: Serialize>(request: &T) -> Result<String> {
    let payload = serde_json::to_vec(request)?;
    Ok(format!("sha256-v1:{:x}", Sha256::digest(payload)))
}

fn fingerprint_mutation_operation(request: &GovernedTaskMutationRequest) -> Result<String> {
    fingerprint_mutation(&request.project_id, &request.task_id, &request.mutation)
}

fn fingerprint_mutation(
    project_id: &str,
    task_id: &GovernedTaskId,
    mutation: &GovernedTaskMutation,
) -> Result<String> {
    #[derive(Serialize)]
    struct SemanticMutation<'a> {
        project_id: &'a str,
        task_id: &'a GovernedTaskId,
        mutation: &'a GovernedTaskMutation,
    }

    // `None` and the materialized default detail have identical transition
    // semantics. Canonicalize them so reload can derive the exact idempotency
    // fingerprint from append-only history without storing raw requests.
    let canonical_mutation = match mutation {
        GovernedTaskMutation::MarkRuntimeExited {
            actor,
            reason: None,
            exit_kind,
        } => GovernedTaskMutation::MarkRuntimeExited {
            actor: actor.clone(),
            reason: Some("runtime exited".to_string()),
            exit_kind: *exit_kind,
        },
        mutation => mutation.clone(),
    };
    fingerprint_request(&SemanticMutation {
        project_id,
        task_id,
        mutation: &canonical_mutation,
    })
}

fn require_idempotent_fingerprint(
    request_id: &GovernedRequestId,
    receipt: &GovernedMutationReceipt,
    request_fingerprint: &str,
) -> Result<()> {
    if receipt.request_fingerprint != request_fingerprint {
        return Err(GovernedTaskStateError::IdempotencyPayloadConflict {
            request_id: request_id.clone(),
        }
        .into());
    }
    Ok(())
}

/// A stored grant must have a shape the daemon could write: canonical, within
/// rule 14, for the task's own role and verification profile, and present only
/// with a role assignment. A hand edit that stays within those limits still
/// loads; and a task with a role but no grant is either legacy or edited, so
/// enforcement must read it as granting nothing.
fn require_stored_role_grant(task: &GovernedTaskRun) -> Result<()> {
    let Some(grant) = &task.role_grant else {
        return Ok(());
    };
    let Some(assignment) = &task.role_assignment else {
        anyhow::bail!(
            "governed task `{}` records a role grant without a role assignment",
            task.id
        );
    };
    if grant.role != assignment.role {
        anyhow::bail!(
            "governed task `{}` records a role grant for `{}`, but its role is `{}`",
            task.id,
            grant.role,
            assignment.role
        );
    }
    if grant.verification_profile != task.verification_profile {
        anyhow::bail!(
            "governed task `{}` records a role grant whose verification profile differs from the task's",
            task.id
        );
    }
    grant
        .validate()
        .with_context(|| format!("Invalid role grant on governed task `{}`", task.id))
}

impl State {
    /// The grant for one role assignment under the project's current
    /// `role_grants` policy. A policy that doesn't parse refuses the
    /// registration rather than falling back to defaults, so a typo can't
    /// quietly change what a role may use.
    pub(crate) fn resolve_role_grant(
        &self,
        assignment: &impulse_ops::role_assignment::AgentRoleAssignment,
        verification_profile: Option<impulse_ops::governed_task::GovernedVerificationProfile>,
    ) -> Result<impulse_ops::role_grant::RoleGrant> {
        let config = self
            .current_config()
            .context("Failed to read the role grant policy")?;
        let policy = impulse_ops::role_grant::RoleGrantPolicy::from_section(&config.role_grants)
            .context("Failed to read the `role_grants` section of config.json")?;
        impulse_ops::role_grant::resolve_role_grant(assignment, verification_profile, &policy)
            .with_context(|| format!("Failed to resolve the grant for role `{}`", assignment.role))
    }
}

fn require_receipt_revision(
    receipt: &GovernedMutationReceipt,
    task: &GovernedTaskRun,
) -> Result<()> {
    if task.revision < receipt.resulting_revision {
        anyhow::bail!(
            "governed task receipt revision {} exceeds current task revision {}",
            receipt.resulting_revision,
            task.revision
        );
    }
    Ok(())
}

/// Loop evidence carried by a claim that is being replayed out of the ledger.
#[derive(Debug, Clone, Copy)]
struct ReplayedClaimEvidence<'a> {
    digest: Option<&'a str>,
    version: Option<u32>,
    /// Whether the stored event for this claim was `LoopTripped`.
    tripped: bool,
}

/// Everything a mutation needs that is not the mutation itself.
///
/// Bundled rather than passed as loose parameters so the replay path and the
/// live path cannot drift, and so a future lane adding another ambient input
/// (actor provenance, for instance) extends one struct instead of every call
/// site.
#[derive(Debug, Clone, Copy)]
struct MutationContext<'a> {
    /// The clock. Live mutations pass the current time; replay passes the
    /// event's own recorded timestamp so clock-derived verdicts reproduce.
    now: &'a str,
    /// Daemon-derived provenance for any operator decision this mutation
    /// records (ADR-0018). Never read from the request payload.
    operator_authentication: OperatorAuthentication,
    /// Set only while replaying a claim event out of the ledger.
    replay_claim: Option<ReplayedClaimEvidence<'a>>,
    /// True while replaying stored history rather than applying a new mutation.
    ///
    /// Preconditions that *reject* a transition must not be evaluated during
    /// replay: a ledger written before the precondition existed recorded a
    /// transition that was legal when it happened, and re-judging it under
    /// today's rules fails the whole ledger closed — taking every unrelated task
    /// in the file down with it. Replay reproduces decisions; it does not
    /// re-authorize them. (Clock-derived *computations*, like the loop verdict,
    /// are the opposite case and are deliberately recomputed — see ADR-0019
    /// rule 11.)
    is_replay: bool,
}

impl<'a> MutationContext<'a> {
    fn live(now: &'a str, operator_authentication: OperatorAuthentication) -> Self {
        Self {
            now,
            operator_authentication,
            replay_claim: None,
            is_replay: false,
        }
    }
}

fn apply_mutation(
    task: &mut GovernedTaskRun,
    mutation: GovernedTaskMutation,
    event_revision: u64,
    context: MutationContext<'_>,
) -> Result<()> {
    let now = context.now;
    let operator_authentication = context.operator_authentication;
    require_capacity(
        "governed task events",
        task.events.len(),
        MAX_GOVERNED_EVENTS,
    )?;
    match mutation {
        GovernedTaskMutation::MaterializeStagedWorktree { staged } => {
            require_actor(&staged.actor, GovernedActorKind::System)?;
            if task.world_scope != WorldScope::StagedAuthoritative {
                return invalid_transition(
                    "only a staged_authoritative world scope materializes a staged worktree",
                );
            }
            if task.staged_worktree.is_some() {
                return invalid_transition("staged worktree was already materialized");
            }
            if task.execution_state != GovernedExecutionState::Registered {
                return invalid_transition(
                    "staged worktree must be materialized before the runtime launches",
                );
            }
            let initial = task
                .initial_subject_revision
                .as_deref()
                .ok_or_else(|| {
                    GovernedTaskStateError::InvalidTransition(
                        "staged world scope lost its registered initial Git OID".to_string(),
                    )
                })?
                .to_string();
            if staged.initial_subject_revision != initial {
                return invalid_transition(
                    "staged worktree must be materialized at the registered initial Git OID",
                );
            }
            require_expected_staged_root(task, &staged.root)?;
            let id = new_record_id("staged-worktree");
            require_shared_config_digest(&staged.shared_config_digest)?;
            task.staged_worktree = Some(StagedWorktree {
                id: id.clone(),
                actor: staged.actor.clone(),
                root: staged.root,
                initial_subject_revision: staged.initial_subject_revision,
                shared_config_digest: staged.shared_config_digest,
                status: StagedWorktreeStatus::Active,
                materialized_at: now.to_string(),
                based_on_revision: task.revision,
            });
            task.events.push(new_event(
                event_revision,
                GovernedTaskEventKind::StagedWorktreeMaterialized,
                staged.actor,
                format!("staged worktree {id} materialized"),
                now,
            ));
        }
        GovernedTaskMutation::DiscardStagedWorktree { actor, reason } => {
            require_actor(&actor, GovernedActorKind::System)?;
            require_text("staged worktree discard reason", &reason)?;
            let discardable = match task.staged_worktree.as_ref() {
                Some(staged) if staged.status == StagedWorktreeStatus::Active => true,
                Some(_) => return invalid_transition("staged worktree was already discarded"),
                None => false,
            };
            if !discardable {
                return invalid_transition("task has no staged worktree to discard");
            }
            if !staged_worktree_is_discardable(task) {
                return invalid_transition(
                    "a staged worktree is discarded only after rejection or a completed promotion",
                );
            }
            if let Some(staged) = task.staged_worktree.as_mut() {
                staged.status = StagedWorktreeStatus::Discarded;
            }
            task.events.push(new_event(
                event_revision,
                GovernedTaskEventKind::StagedWorktreeDiscarded,
                actor,
                reason,
                now,
            ));
        }
        GovernedTaskMutation::RecordPromotion { promotion } => {
            // Task-state preconditions live in one predicate so the daemon
            // endpoint and a shared `impulse-ops` helper can be checked against
            // the ledger's real rule instead of restating it. Input-bound checks
            // stay here, because they read `promotion`. Order matters: the
            // predicate proves `staged` and `claim` exist, which the checks
            // below then borrow.
            record_promotion_preconditions_hold(task).map_err(|failure| {
                GovernedTaskStateError::InvalidTransition(failure.to_string())
            })?;
            require_actor(&promotion.actor, GovernedActorKind::System)?;
            let staged = task
                .active_staged_worktree()
                .expect("precondition proved an active staged worktree")
                .clone();
            if promotion.initial_subject_revision != staged.initial_subject_revision {
                return invalid_transition(
                    "promotion must reference the staged worktree's initial Git OID",
                );
            }
            let claim = task
                .latest_claim()
                .expect("precondition proved a current worker claim");
            if promotion.accepted_revision != claim.subject_revision {
                return invalid_transition(
                    "promotion must reference the accepted claim's subject revision",
                );
            }
            validate_promotion_outcome(&promotion)?;
            let id = new_record_id("promotion");
            let summary = promotion_summary(&promotion.outcome);
            task.promotions.push(GovernedPromotion {
                id: id.clone(),
                actor: promotion.actor.clone(),
                accepted_revision: promotion.accepted_revision,
                initial_subject_revision: promotion.initial_subject_revision,
                outcome: promotion.outcome,
                recorded_at: now.to_string(),
                based_on_revision: task.revision,
            });
            task.events.push(new_event(
                event_revision,
                GovernedTaskEventKind::PromotionRecorded,
                promotion.actor,
                format!("promotion {id} recorded as {summary}"),
                now,
            ));
        }
        GovernedTaskMutation::TakeOverWorker { actor, reason } => {
            // The lease is the daemon's or the operator's to hand over; a
            // worker cannot raise its own generation (blueprint rule 5).
            if !matches!(
                actor.kind,
                GovernedActorKind::System | GovernedActorKind::Operator
            ) {
                return invalid_transition(
                    "only the daemon or an operator can take over a worker lease",
                );
            }
            require_text("worker takeover reason", &reason)?;
            // Takeover answers a worker that stopped renewing while its run is
            // still live. An exited or never-launched run has no lease to take,
            // and a settled review has nothing left for a new worker to do.
            if task.execution_state != GovernedExecutionState::Running {
                return invalid_transition(
                    "a worker lease is taken over only while the run is running",
                );
            }
            if matches!(
                task.review_state,
                GovernedReviewState::Accepted | GovernedReviewState::Rejected
            ) {
                return invalid_transition("a settled review has no worker lease to take over");
            }
            // Once the worker has handed in a claim, its part is done until
            // the review sends work back (ChangesRequested, VerificationFailed),
            // which reopens the lease. A takeover in between would fence no
            // one and leave the old generation's claim under review. Replay
            // does not re-judge this: a ledger written before the rule may
            // hold such a takeover, and refusing it would fail the whole
            // ledger closed (see `MutationContext::is_replay`).
            if !context.is_replay
                && matches!(
                    task.review_state,
                    GovernedReviewState::AwaitingVerification
                        | GovernedReviewState::AwaitingSupervisor
                        | GovernedReviewState::AwaitingOperator
                        | GovernedReviewState::Escalated
                )
            {
                return invalid_transition(
                    "a claim is under review; take over only after it is sent back",
                );
            }
            if task.world_scope.requires_staged_worktree()
                && task.active_staged_worktree().is_none()
            {
                return invalid_transition(
                    "a staged_authoritative takeover requires an active staged worktree",
                );
            }
            task.events.push(new_event(
                event_revision,
                GovernedTaskEventKind::WorkerTakenOver,
                actor,
                reason,
                now,
            ));
        }
        GovernedTaskMutation::MarkRunning { actor } => {
            require_actor(&actor, GovernedActorKind::System)?;
            if task.execution_state != GovernedExecutionState::Registered {
                return invalid_transition("only a registered task can start running");
            }
            // ADR-0019, 2026-09-12 post-merge fix. Execution state alone is not
            // enough: a staged task whose worktree has not been materialized has
            // no directory to launch into, and the contract used to fall back to
            // the canonical workspace, handing the Builder authoritative
            // filesystem access under a record that says `staged_authoritative`.
            // Refuse the transition instead, so the scope cannot be defeated by
            // a launcher that simply skipped materialization.
            //
            // Live mutations only. A #50-era ledger can hold a staged task that
            // reached `running` without a worktree — that is the bug — and
            // enforcing this during replay would make such a ledger unloadable
            // in its entirety rather than merely unable to repeat the mistake.
            if !context.is_replay && task.world_scope == WorldScope::StagedAuthoritative {
                match task.active_staged_worktree() {
                    None => {
                        return invalid_transition(
                            "a staged_authoritative task starts running only after its staged worktree is materialized",
                        );
                    }
                    // A worktree whose pin this build cannot compare is a dead
                    // end, not a slow start: every producer refuses to run Git
                    // in it, so launching a Builder there burns a run that can
                    // never claim, verify, or promote. Refuse at the transition
                    // and name the way out.
                    Some(staged) if !staged.shared_config_digest.is_comparable() => {
                        return invalid_transition(
                            "the staged worktree's shared-repository-configuration pin cannot be compared by this build; discard the staged worktree and re-materialize it before starting the runtime",
                        );
                    }
                    Some(_) => {}
                }
            }
            task.execution_state = GovernedExecutionState::Running;
            task.events.push(new_event(
                event_revision,
                GovernedTaskEventKind::Running,
                actor,
                "runtime launch acknowledged".to_string(),
                now,
            ));
        }
        GovernedTaskMutation::MarkLaunchFailed { actor, reason } => {
            require_actor(&actor, GovernedActorKind::System)?;
            require_text("launch failure reason", &reason)?;
            if task.execution_state != GovernedExecutionState::Registered {
                return invalid_transition("launch failure requires a registered task");
            }
            task.execution_state = GovernedExecutionState::LaunchFailed;
            task.events.push(new_event(
                event_revision,
                GovernedTaskEventKind::LaunchFailed,
                actor,
                reason,
                now,
            ));
        }
        GovernedTaskMutation::MarkRuntimeExited {
            actor,
            reason,
            exit_kind,
        } => {
            require_actor(&actor, GovernedActorKind::System)?;
            if task.execution_state != GovernedExecutionState::Running {
                return invalid_transition("runtime exit requires a running task");
            }
            if let Some(reason) = reason.as_deref() {
                require_text("runtime exit reason", reason)?;
            }
            task.execution_state = GovernedExecutionState::RuntimeExited;
            task.exit_kind = exit_kind;
            task.events.push(new_event(
                event_revision,
                GovernedTaskEventKind::RuntimeExited,
                actor,
                reason.unwrap_or_else(|| "runtime exited".to_string()),
                now,
            ));
        }
        GovernedTaskMutation::SubmitClaim { claim } => {
            require_capacity(
                "worker claims",
                task.claims.len(),
                MAX_GOVERNED_RECORDS_PER_KIND,
            )?;
            require_actor(&claim.actor, GovernedActorKind::Worker)?;
            if claim.actor.id != task.agent_id {
                return invalid_transition("worker claim actor does not match assigned agent");
            }
            if !matches!(
                task.execution_state,
                GovernedExecutionState::Running | GovernedExecutionState::RuntimeExited
            ) {
                return invalid_transition("claim requires a launched or exited runtime");
            }
            // An answered operator cancel wins over a later worker claim, for
            // both staged and authoritative scope. Output already on the task
            // stays; only the new claim is refused. Replay does not re-judge:
            // a ledger written before this gate may already contain the
            // transition (see `MutationContext::is_replay`).
            if !context.is_replay && task.exit_kind == GovernedExitKind::OperatorCancelled {
                return invalid_transition("run was cancelled; claim refused");
            }
            if !matches!(
                task.review_state,
                GovernedReviewState::AwaitingClaim
                    | GovernedReviewState::ChangesRequested
                    | GovernedReviewState::VerificationFailed
            ) {
                return invalid_transition("review state does not accept a worker claim");
            }
            // A staged claim names work in the disposable checkout. After
            // discard — or if the checkout was never materialized — there is
            // no tree to claim against. Authoritative tasks have no staged
            // worktree and stay admissible. Replay does not re-judge this: a
            // ledger written before the gate may already contain the
            // transition, and failing it closed would unload every other task
            // in the file (see `MutationContext::is_replay`).
            if !context.is_replay
                && task.world_scope.requires_staged_worktree()
                && task.active_staged_worktree().is_none()
            {
                return invalid_transition(
                    "a staged_authoritative claim requires an active staged worktree",
                );
            }
            require_text("claim summary", &claim.summary)?;
            require_bounded_text(
                "claim subject revision",
                &claim.subject_revision,
                MAX_GOVERNED_REFERENCE_BYTES,
            )?;
            validate_reference_ids("claim artifact ids", &claim.artifact_ids)?;
            if let Some(diff_ref) = claim.diff_ref.as_deref() {
                require_project_relative_ref("claim diff ref", diff_ref)?;
            }
            // ADR-0019 rule 6: a staged Builder claim is admitted under the
            // governed loop contract. The verdict is derived only from stored
            // counts and stored timestamps, so replaying this history produces
            // the same verdict it produced when the event was first written.
            let loop_state = governed_builder_loop_state(task, now, context.replay_claim)?;
            let id = new_record_id("claim");
            task.claims.push(WorkerCompletionClaim {
                id: id.clone(),
                actor: claim.actor.clone(),
                summary: claim.summary,
                subject_revision: claim.subject_revision,
                artifact_ids: claim.artifact_ids,
                diff_ref: claim.diff_ref,
                loop_report_digest: loop_state.as_ref().map(|state| state.report_digest.clone()),
                loop_report_version: loop_state.as_ref().map(|state| state.report_version),
                submitted_at: now.to_string(),
                based_on_revision: task.revision,
            });
            match loop_state.as_ref().and_then(|state| state.trip.as_ref()) {
                Some(trip) => {
                    task.review_state = GovernedReviewState::Escalated;
                    task.events.push(new_event(
                        event_revision,
                        GovernedTaskEventKind::LoopTripped,
                        claim.actor,
                        format!("worker completion claim {id} tripped the governed Builder loop contract: {trip}"),
                        now,
                    ));
                }
                None => {
                    task.review_state = GovernedReviewState::AwaitingVerification;
                    task.events.push(new_event(
                        event_revision,
                        GovernedTaskEventKind::ClaimSubmitted,
                        claim.actor,
                        format!("worker completion claim {id} submitted"),
                        now,
                    ));
                }
            }
        }
        GovernedTaskMutation::RecordVerification { verification } => {
            require_capacity(
                "verification records",
                task.verifications.len(),
                MAX_GOVERNED_RECORDS_PER_KIND,
            )?;
            require_actor(&verification.actor, GovernedActorKind::Verifier)?;
            if task.review_state != GovernedReviewState::AwaitingVerification {
                return invalid_transition("verification requires an awaiting-verification task");
            }
            let claim = task.latest_claim().ok_or_else(|| {
                GovernedTaskStateError::InvalidTransition(
                    "verification requires a worker claim".to_string(),
                )
            })?;
            if verification.claim_id != claim.id {
                return invalid_transition("verification must reference the latest claim");
            }
            if verification.subject_revision != claim.subject_revision {
                return invalid_transition(
                    "verification subject revision must match the latest claim",
                );
            }
            validate_verification(&verification)?;
            let id = new_record_id("verification");
            let outcome = verification.outcome;
            task.verifications.push(GovernedVerification {
                id: id.clone(),
                actor: verification.actor.clone(),
                claim_id: verification.claim_id,
                subject_revision: verification.subject_revision,
                policy: verification.policy,
                outcome,
                commands: verification.commands,
                artifact_ids: verification.artifact_ids,
                notes: verification.notes,
                recorded_at: now.to_string(),
                based_on_revision: task.revision,
            });
            task.review_state = if outcome == GovernedVerificationOutcome::Passed {
                GovernedReviewState::AwaitingSupervisor
            } else {
                GovernedReviewState::VerificationFailed
            };
            task.events.push(new_event(
                event_revision,
                GovernedTaskEventKind::VerificationRecorded,
                verification.actor,
                format!("verification {id} recorded as {outcome:?}"),
                now,
            ));
        }
        GovernedTaskMutation::RecordSupervisorVerdict { verdict } => {
            require_capacity(
                "supervisor verdicts",
                task.supervisor_verdicts.len(),
                MAX_GOVERNED_RECORDS_PER_KIND,
            )?;
            require_actor(&verdict.actor, GovernedActorKind::Supervisor)?;
            if !matches!(
                task.review_state,
                GovernedReviewState::AwaitingSupervisor | GovernedReviewState::VerificationFailed
            ) {
                return invalid_transition("supervisor verdict requires current verification");
            }
            require_text("supervisor rationale", &verdict.rationale)?;
            let verification = task.latest_verification().ok_or_else(|| {
                GovernedTaskStateError::InvalidTransition(
                    "supervisor verdict requires verification".to_string(),
                )
            })?;
            if verdict.verification_id != verification.id {
                return invalid_transition("supervisor verdict must reference latest verification");
            }
            if verdict.verdict == SupervisorVerdictKind::RecommendAccept
                && verification.outcome != GovernedVerificationOutcome::Passed
            {
                return invalid_transition("accept recommendation requires passing verification");
            }
            let id = new_record_id("supervisor-verdict");
            let verdict_kind = verdict.verdict;
            task.supervisor_verdicts.push(SupervisorVerdict {
                id: id.clone(),
                actor: verdict.actor.clone(),
                verification_id: verdict.verification_id,
                verdict: verdict_kind,
                rationale: verdict.rationale,
                decided_at: now.to_string(),
                based_on_revision: task.revision,
            });
            task.review_state = match verdict_kind {
                SupervisorVerdictKind::RecommendAccept => GovernedReviewState::AwaitingOperator,
                SupervisorVerdictKind::ChangesRequested => GovernedReviewState::ChangesRequested,
                SupervisorVerdictKind::Escalate => GovernedReviewState::Escalated,
            };
            task.events.push(new_event(
                event_revision,
                GovernedTaskEventKind::SupervisorVerdictRecorded,
                verdict.actor,
                format!("supervisor verdict {id} recorded as {verdict_kind:?}"),
                now,
            ));
        }
        GovernedTaskMutation::RecordOperatorDecision { decision } => {
            require_capacity(
                "operator decisions",
                task.operator_decisions.len(),
                MAX_GOVERNED_RECORDS_PER_KIND,
            )?;
            require_actor(&decision.actor, GovernedActorKind::Operator)?;
            if task.review_state != GovernedReviewState::AwaitingOperator {
                return invalid_transition("operator decision requires awaiting-operator state");
            }
            require_text("operator rationale", &decision.rationale)?;
            let supervisor = task.latest_supervisor_verdict().ok_or_else(|| {
                GovernedTaskStateError::InvalidTransition(
                    "operator decision requires supervisor verdict".to_string(),
                )
            })?;
            if decision.supervisor_verdict_id != supervisor.id
                || supervisor.verdict != SupervisorVerdictKind::RecommendAccept
            {
                return invalid_transition(
                    "operator decision must reference latest accept recommendation",
                );
            }
            let id = new_record_id("operator-decision");
            let decision_kind = decision.decision;
            task.operator_decisions.push(OperatorDecision {
                id: id.clone(),
                actor: decision.actor.clone(),
                supervisor_verdict_id: decision.supervisor_verdict_id,
                decision: decision_kind,
                rationale: decision.rationale,
                decided_at: now.to_string(),
                based_on_revision: task.revision,
                authentication: operator_authentication,
            });
            task.review_state = match decision_kind {
                OperatorDecisionKind::Approve => GovernedReviewState::Accepted,
                OperatorDecisionKind::Reject => GovernedReviewState::Rejected,
            };
            task.events.push(new_event(
                event_revision,
                GovernedTaskEventKind::OperatorDecisionRecorded,
                decision.actor,
                format!("operator decision {id} recorded as {decision_kind:?}"),
                now,
            ));
        }
        GovernedTaskMutation::RecordCapabilityEvidence { actor, evidence } => {
            require_capacity(
                "capability evidence records",
                task.capability_evidence.len(),
                MAX_GOVERNED_RECORDS_PER_KIND,
            )?;
            require_actor(&actor, GovernedActorKind::System)?;
            evidence.validate().map_err(|error| {
                GovernedTaskStateError::Contract(GovernedTaskContractError::InvalidField {
                    field: "evidence",
                    message: error.to_string(),
                })
            })?;
            // Evidence about another runtime kind says nothing about this
            // task's runtime. Live only, like every refusing precondition.
            if !context.is_replay
                && task
                    .role_compatibility
                    .as_ref()
                    .is_some_and(|compatibility| compatibility.platform != evidence.platform)
            {
                return invalid_transition(
                    "capability evidence names a runtime kind other than the task's",
                );
            }
            // ADR-0025 rule 8: a downgrade of a capability the role depends
            // on stops the work. A settled review stays settled; the evidence
            // is still recorded.
            let lowered = task
                .role_compatibility
                .as_ref()
                .map(|compatibility| lowered_requirements(compatibility, &evidence))
                .unwrap_or_default();
            let settled = matches!(
                task.review_state,
                GovernedReviewState::Accepted
                    | GovernedReviewState::Rejected
                    | GovernedReviewState::Escalated
            );
            let escalated = !lowered.is_empty() && !settled;
            let id = new_record_id("capability-evidence");
            let source = match (&evidence.outcome, evidence.version.as_deref()) {
                (ProbeOutcome::Ok, Some(version)) => {
                    format!("{} {version}", evidence.platform)
                }
                (ProbeOutcome::Ok, None) => evidence.platform.to_string(),
                (ProbeOutcome::Failed { .. }, _) => {
                    format!("{} (probe failed, absent)", evidence.platform)
                }
                (ProbeOutcome::Unavailable, _) => {
                    format!("{} (probe unavailable, absent)", evidence.platform)
                }
            };
            let lowered_text = lowered
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ");
            let (kind, detail) = if escalated {
                task.review_state = GovernedReviewState::Escalated;
                (
                    GovernedTaskEventKind::CapabilityDowngraded,
                    format!(
                        "capability evidence {id} from {source} lowered {lowered_text}; review escalated"
                    ),
                )
            } else if lowered.is_empty() {
                (
                    GovernedTaskEventKind::CapabilityEvidenceRecorded,
                    format!("capability evidence {id} recorded from {source}"),
                )
            } else {
                (
                    GovernedTaskEventKind::CapabilityEvidenceRecorded,
                    format!(
                        "capability evidence {id} from {source} lowered {lowered_text}; review was already settled"
                    ),
                )
            };
            task.capability_evidence.push(GovernedCapabilityEvidence {
                id,
                actor: actor.clone(),
                evidence,
                lowered,
                escalated,
                recorded_at: now.to_string(),
                based_on_revision: task.revision,
            });
            task.events.push(new_event(
                event_revision,
                kind,
                actor,
                truncate_to_bytes(&detail, MAX_CAPABILITY_EVENT_DETAIL_BYTES).to_string(),
                now,
            ));
        }
        GovernedTaskMutation::NoteProducerReservationInterrupted { actor, reason } => {
            // A pure observability note: it does not transition
            // execution_state or review_state, and is valid at any point in
            // the lifecycle, since the crash it records can interrupt any
            // daemon-owned producer regardless of current review state.
            require_actor(&actor, GovernedActorKind::System)?;
            require_text("producer reservation interruption reason", &reason)?;
            task.events.push(new_event(
                event_revision,
                GovernedTaskEventKind::ProducerReservationInterrupted,
                actor,
                reason,
                now,
            ));
        }
    }
    Ok(())
}

/// Deterministic loop verdict plus the digest of the evidence it was derived
/// from. `None` for any task that is not under the staged Builder scope, which
/// is what keeps every pre-ADR-0019 ledger replaying byte-for-byte.
struct GovernedLoopState {
    trip: Option<LoopTrip>,
    report_digest: String,
    report_version: u32,
}

fn governed_builder_loop_state(
    task: &GovernedTaskRun,
    now: &str,
    replay: Option<ReplayedClaimEvidence<'_>>,
) -> Result<Option<GovernedLoopState>> {
    if task.world_scope != WorldScope::StagedAuthoritative {
        return Ok(None);
    }
    // A claim written under a different evidence version cannot be recomputed:
    // the budget constants or the report shape it was digested under are gone.
    // Replay it verbatim instead, so revising a constant can never make an
    // existing ledger unloadable.
    if let Some(replay) = replay {
        if replay.version != Some(current_governed_loop_version()) {
            let (Some(digest), Some(version)) = (replay.digest, replay.version) else {
                return Ok(None);
            };
            return Ok(Some(GovernedLoopState {
                trip: replay.tripped.then_some(LoopTrip::RoundCap {
                    rounds: task.claims.len(),
                }),
                report_digest: digest.to_string(),
                report_version: version,
            }));
        }
    }
    let contract = LoopContract::governed_builder();
    contract
        .validate()
        .context("governed Builder loop contract is unusable")?;
    let elapsed = elapsed_between(&task.created_at, now)?;
    let failure = trailing_verification_failure_streak(task);
    let observed = LoopObservation {
        rounds_used: task.claims.len(),
        elapsed,
        same_error: failure
            .as_ref()
            .map(|(signature, streak)| SameErrorObservation {
                tool: GOVERNED_VERIFICATION_TOOL,
                streak: *streak,
                signature: signature.as_str(),
            }),
    };
    let trip = contract.budget.evaluate_observed(&observed);
    let report = LoopReport {
        contract: contract.name.clone(),
        termination: match trip.clone() {
            Some(trip) => LoopTermination::Tripped { trip },
            None => LoopTermination::Completed,
        },
        rounds_used: task.claims.len().saturating_add(1),
        tool_calls: task.verifications.len(),
        tool_errors: task
            .verifications
            .iter()
            .filter(|verification| verification.outcome != GovernedVerificationOutcome::Passed)
            .count(),
        tool_calls_interrupted: 0,
        // The governed Builder contract sets no context budget, so this
        // report can never carry a compaction; the field is skipped when zero
        // so existing `loop_report_digest` values stay reproducible.
        compactions: 0,
        // Likewise empty: the daemon never sees the Builder's tool calls.
        calls_by_tool: std::collections::BTreeMap::new(),
        // Zero for the same reason, and skipped when zero: the daemon never
        // sees the Builder's model usage.
        tokens_used: 0,
        cost_micro_usd: 0,
        unpriced_rounds: 0,
        elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
    };
    let version = current_governed_loop_version();
    Ok(Some(GovernedLoopState {
        trip,
        report_digest: governed_loop_report_digest(&report, version)?,
        report_version: version,
    }))
}

/// Digest input is the key-order-independent canonical JSON of the report,
/// prefixed by the evidence version, so a digest is only ever compared against
/// one computed the same way under the same version.
fn governed_loop_report_digest(report: &LoopReport, version: u32) -> Result<String> {
    let value = serde_json::to_value(report)
        .context("Failed to serialize the governed Builder loop report")?;
    let mut hasher = Sha256::new();
    hasher.update(b"impulse-governed-loop-report-v");
    hasher.update(version.to_string().as_bytes());
    hasher.update([0]);
    hasher.update(canonical_json(&value).as_bytes());
    Ok(format!("sha256:{:x}", hasher.finalize()))
}

/// Compare a replayed claim's loop evidence with what the ledger stored.
///
/// A claim written under a different evidence version is checked only for
/// structural coherence: its digest cannot be recomputed, because the constants
/// and report shape it was digested under no longer exist in this build. A
/// claim written under the running version must reproduce its digest exactly.
fn require_replayed_loop_evidence(
    revision: u64,
    stored: &WorkerCompletionClaim,
    replayed: &WorkerCompletionClaim,
) -> Result<()> {
    match (&stored.loop_report_digest, stored.loop_report_version) {
        // A pre-ADR-0019 claim, or any claim outside the staged world scope.
        (None, None) => return Ok(()),
        (Some(digest), Some(_)) => {
            require_sha256_digest("claim loop report digest", digest)?;
        }
        _ => anyhow::bail!(
            "governed task claim at revision {revision} carries loop evidence with a missing digest or version"
        ),
    }
    if stored.loop_report_version != Some(current_governed_loop_version()) {
        return Ok(());
    }
    if replayed.loop_report_digest != stored.loop_report_digest
        || replayed.loop_report_version != stored.loop_report_version
    {
        anyhow::bail!(
            "governed task claim at revision {revision} does not replay to its stored loop report digest"
        );
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// Test seam for P1-3: pretend the running build is on a later evidence
    /// version so a ledger written under the current one can be reloaded.
    static GOVERNED_LOOP_VERSION_OVERRIDE: std::cell::Cell<Option<u32>> =
        const { std::cell::Cell::new(None) };
}

fn current_governed_loop_version() -> u32 {
    #[cfg(test)]
    {
        if let Some(version) = GOVERNED_LOOP_VERSION_OVERRIDE.with(std::cell::Cell::get) {
            return version;
        }
    }
    GOVERNED_BUILDER_LOOP_VERSION
}

/// Loop "tool" identity for governed Builder failures. The daemon never sees
/// the Builder's own tool calls; the repeated failure it can observe is a
/// verification that keeps failing the same way.
const GOVERNED_VERIFICATION_TOOL: &str = "governed_verification";

fn verification_failure_signature(verification: &GovernedVerification) -> Option<String> {
    if verification.outcome != GovernedVerificationOutcome::Failed {
        return None;
    }
    verification
        .commands
        .iter()
        .find(|command| !command.success)
        .map(|command| command.name.clone())
        .or_else(|| verification.notes.clone())
        .or_else(|| Some(verification.policy.clone()))
}

/// Length of the trailing run of verifications that failed the same way. A
/// passing or inconclusive verification, or a different failure, resets it.
fn trailing_verification_failure_streak(task: &GovernedTaskRun) -> Option<(String, usize)> {
    let mut signature: Option<String> = None;
    let mut streak = 0usize;
    for verification in task.verifications.iter().rev() {
        let Some(current) = verification_failure_signature(verification) else {
            break;
        };
        match signature.as_deref() {
            None => {
                signature = Some(current);
                streak = 1;
            }
            Some(previous) if previous == current => streak += 1,
            Some(_) => break,
        }
    }
    signature.map(|signature| (signature, streak))
}

fn elapsed_between(start: &str, end: &str) -> Result<std::time::Duration> {
    let start = chrono::DateTime::parse_from_rfc3339(start)
        .context("governed task creation timestamp must be a valid RFC 3339 timestamp")?;
    let end = chrono::DateTime::parse_from_rfc3339(end)
        .context("governed task event timestamp must be a valid RFC 3339 timestamp")?;
    let millis = end
        .signed_duration_since(start)
        .num_milliseconds()
        .max(0)
        .unsigned_abs();
    Ok(std::time::Duration::from_millis(millis))
}

fn require_expected_staged_root(task: &GovernedTaskRun, root: &str) -> Result<()> {
    let expected = task
        .expected_staged_worktree_root()
        .map_err(GovernedTaskStateError::Contract)?;
    let received = Path::new(root);
    if !received.is_absolute() || received != expected {
        return invalid_transition(&format!(
            "staged worktree root must be the daemon-derived path {}",
            expected.display()
        ));
    }
    Ok(())
}

/// Every state a staged worktree can legitimately be reclaimed from.
///
/// The first version of this allowed only `Rejected` and a promoted `Accepted`,
/// which leaked the worktree for exactly the terminal state this ADR's own loop
/// contract produces (`Escalated`) and for a runtime that never came up.
/// Why a `RecordPromotion` mutation cannot be applied to a task's current state.
///
/// One variant per task-state precondition, each carrying the exact message the
/// arm used to produce inline, so extracting them changed nothing an operator
/// reads. Input-bound checks (actor kind, the two revision identities, outcome
/// validation) are not here: they read the `GovernedPromotionInput`, which this
/// predicate deliberately does not take.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum PromotionPreconditionFailure {
    #[error("governed promotions reached its limit of {limit}")]
    CapacityExhausted { limit: usize },
    #[error("only a staged_authoritative world scope promotes an outcome")]
    NotStagedScope,
    #[error("promotion requires an accepted governed task")]
    NotAccepted,
    #[error("promotion requires an active staged worktree")]
    NoActiveStagedWorktree,
    #[error("promotion requires an accepted worker claim")]
    NoClaim,
    #[error("this governed outcome was already promoted")]
    AlreadyPromoted,
}

/// The task-state half of `RecordPromotion`'s preconditions.
///
/// Called from the `RecordPromotion` arm of `apply_mutation`, so the predicate
/// and the mutation cannot drift: a predicate that merely restated the arm
/// would be the failure mode the cross-check test exists to catch. `pub(crate)`
/// so `src/daemon/governed_wiring.rs` can assert the shared
/// `impulse_ops::governed_wiring::governed_outcome_is_promotable` never promises
/// a promotion this ledger would refuse.
pub(crate) fn record_promotion_preconditions_hold(
    task: &GovernedTaskRun,
) -> Result<(), PromotionPreconditionFailure> {
    if task.promotions.len() >= MAX_GOVERNED_RECORDS_PER_KIND {
        return Err(PromotionPreconditionFailure::CapacityExhausted {
            limit: MAX_GOVERNED_RECORDS_PER_KIND,
        });
    }
    if task.world_scope != WorldScope::StagedAuthoritative {
        return Err(PromotionPreconditionFailure::NotStagedScope);
    }
    if task.review_state != GovernedReviewState::Accepted {
        return Err(PromotionPreconditionFailure::NotAccepted);
    }
    if task.active_staged_worktree().is_none() {
        return Err(PromotionPreconditionFailure::NoActiveStagedWorktree);
    }
    if task.latest_claim().is_none() {
        return Err(PromotionPreconditionFailure::NoClaim);
    }
    if task
        .latest_promotion()
        .is_some_and(|previous| previous.outcome.is_promoted())
    {
        return Err(PromotionPreconditionFailure::AlreadyPromoted);
    }
    Ok(())
}

// `pub(crate)` for one reason: the daemon must refuse a discard *before* it
// deletes the checkout, so `impulse_ops::governed_wiring` carries a copy of
// this rule as a preflight. A cross-check test in `src/daemon/governed_wiring.rs`
// runs both over the same state matrix so the two cannot drift silently. This
// function remains the enforcing authority.
pub(crate) fn staged_worktree_is_discardable(task: &GovernedTaskRun) -> bool {
    // A runtime that failed to launch leaves a worktree nothing will ever use,
    // whatever the review state says.
    if task.execution_state == GovernedExecutionState::LaunchFailed {
        return true;
    }
    // A mid-run cancel marks the runtime exited while review is still awaiting
    // a claim. That checkout will not be promoted, so it is reclaimable the
    // same way a launch failure is. An accepted exit is a different state: the
    // happy-path promote window stays protected until a promotion outcome
    // exists (see the `Accepted` arm below). Keep this clause identical to
    // `impulse_ops::governed_wiring::staged_worktree_is_discardable`.
    if task.execution_state == GovernedExecutionState::RuntimeExited
        && task.review_state == GovernedReviewState::AwaitingClaim
    {
        return true;
    }
    // ADR-0025 rule 8: a capability downgrade escalates mid-work, while the
    // Builder may still be writing in the checkout. The escalation is
    // terminal, but the checkout is kept until the runtime's exit is
    // recorded. Keep this clause identical to
    // `impulse_ops::governed_wiring::staged_worktree_is_discardable`.
    if impulse_ops::governed_wiring::escalated_by_capability_downgrade_while_running(task) {
        return false;
    }
    // A worktree whose shared-configuration pin this build cannot compare —
    // absent, or recorded under a superseded digest scheme — can never be
    // promoted, so discarding it is the only way forward. A Builder still
    // working in it is stopped first, which the clause above then covers.
    // Keep this clause identical to
    // `impulse_ops::governed_wiring::staged_worktree_is_discardable`.
    let builder_still_working = task.execution_state == GovernedExecutionState::Running
        && !matches!(
            task.review_state,
            GovernedReviewState::Accepted
                | GovernedReviewState::Rejected
                | GovernedReviewState::Escalated
        );
    if !builder_still_working
        && task
            .staged_worktree
            .as_ref()
            .is_some_and(|staged| !staged.shared_config_digest.is_comparable())
    {
        return true;
    }
    match task.review_state {
        // Terminal: the operator declined, or the loop contract tripped and the
        // task accepts no further claims.
        GovernedReviewState::Rejected | GovernedReviewState::Escalated => true,
        // Promoted (work is canonical, the checkout is spent) or blocked (the
        // operator may reclaim the space instead of retrying).
        GovernedReviewState::Accepted => task.latest_promotion().is_some(),
        _ => false,
    }
}

fn promotion_summary(outcome: &GovernedPromotionOutcome) -> String {
    match outcome {
        GovernedPromotionOutcome::Promoted { promoted_revision } => {
            format!("promoted to {promoted_revision}")
        }
        GovernedPromotionOutcome::PromotionBlocked {
            canonical_head,
            reason,
        } => {
            format!("blocked ({reason}); canonical head is {canonical_head}")
        }
    }
}

fn validate_promotion_outcome(promotion: &GovernedPromotionInput) -> Result<()> {
    require_commit_oid("promotion accepted revision", &promotion.accepted_revision)?;
    require_commit_oid(
        "promotion initial subject revision",
        &promotion.initial_subject_revision,
    )?;
    match &promotion.outcome {
        GovernedPromotionOutcome::Promoted { promoted_revision } => {
            require_commit_oid("promoted revision", promoted_revision)?;
            if promoted_revision != &promotion.accepted_revision {
                return invalid_transition(
                    "a promoted outcome must land exactly the accepted subject revision",
                );
            }
        }
        GovernedPromotionOutcome::PromotionBlocked {
            canonical_head,
            reason,
        } => {
            require_commit_oid("blocked canonical head", canonical_head)?;
            // A detached canonical HEAD can legitimately still be sitting on the
            // initial OID; a "head moved" block cannot.
            if matches!(
                reason,
                PromotionBlockedReason::CanonicalHeadMoved
                    | PromotionBlockedReason::ConcurrentBranchUpdate
            ) && canonical_head == &promotion.initial_subject_revision
            {
                return invalid_transition(
                    "a promotion is blocked on a moved head only when that head differs from the initial OID",
                );
            }
        }
    }
    Ok(())
}

/// Every present component digest must be well formed. Absence is a legitimate
/// value (the file does not exist) and is pinned as such.
fn require_shared_config_digest(pin: &SharedRepositoryConfigPin) -> Result<()> {
    // `Unknown` is a legitimate stored value: a worktree materialized before the
    // pin existed. Promotion refuses on it; the ledger must still load.
    let Some(digest) = pin.recorded() else {
        return Ok(());
    };
    require_sha256_digest(
        "staged worktree repository config digest",
        &digest.repository_config,
    )?;
    for (label, component) in [
        (
            "staged worktree worktree-config digest",
            &digest.worktree_config,
        ),
        (
            "staged worktree info-attributes digest",
            &digest.info_attributes,
        ),
    ] {
        if let Some(component) = component {
            require_sha256_digest(label, component)?;
        }
    }
    Ok(())
}

fn require_commit_oid(label: &str, value: &str) -> Result<()> {
    if !matches!(value.len(), 40 | 64)
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return invalid_transition(&format!(
            "{label} must be a 40- or 64-character lowercase hexadecimal Git commit OID"
        ));
    }
    Ok(())
}

fn validate_verification(
    verification: &impulse_ops::governed_task::GovernedVerificationInput,
) -> Result<()> {
    require_bounded_text(
        "verification subject revision",
        &verification.subject_revision,
        MAX_GOVERNED_REFERENCE_BYTES,
    )?;
    require_bounded_text(
        "verification policy",
        &verification.policy,
        MAX_GOVERNED_REFERENCE_BYTES,
    )?;
    if verification.commands.len() > MAX_GOVERNED_COMMANDS {
        return invalid_transition(&format!(
            "verification commands must contain at most {MAX_GOVERNED_COMMANDS} entries"
        ));
    }
    validate_reference_ids("verification artifact ids", &verification.artifact_ids)?;
    if let Some(notes) = verification.notes.as_deref() {
        require_text("verification notes", notes)?;
    }
    if matches!(
        verification.outcome,
        GovernedVerificationOutcome::Passed | GovernedVerificationOutcome::Failed
    ) && verification.commands.is_empty()
    {
        return invalid_transition("passed or failed verification requires command evidence");
    }
    if verification.outcome == GovernedVerificationOutcome::Passed
        && verification.commands.iter().any(|command| !command.success)
    {
        return invalid_transition("passing verification cannot contain failed commands");
    }
    if verification.outcome == GovernedVerificationOutcome::Failed
        && verification.commands.iter().all(|command| command.success)
    {
        return invalid_transition("failed verification requires at least one failed command");
    }
    for command in &verification.commands {
        require_bounded_text(
            "verification command name",
            &command.name,
            MAX_GOVERNED_REFERENCE_BYTES,
        )?;
        require_bounded_text(
            "verification command executable",
            &command.executable,
            MAX_GOVERNED_REFERENCE_BYTES,
        )?;
        if command.redacted_args.len() > MAX_GOVERNED_COMMAND_ARGS {
            return invalid_transition(&format!(
                "verification command evidence must contain at most {MAX_GOVERNED_COMMAND_ARGS} redacted arguments"
            ));
        }
        for argument in &command.redacted_args {
            if argument.contains('\0') || argument.len() > MAX_GOVERNED_COMMAND_ARG_BYTES {
                return invalid_transition(&format!(
                    "verification command arguments must be NUL-free and at most {MAX_GOVERNED_COMMAND_ARG_BYTES} bytes"
                ));
            }
        }
        require_sha256_digest("verification command digest", &command.command_digest)?;
        match (command.success, command.exit_code) {
            (true, Some(0)) | (false, None) => {}
            (false, Some(code)) if code != 0 => {}
            _ => {
                return invalid_transition(
                    "verification command success must agree with its process exit code",
                );
            }
        }
        require_sha256_digest("verification output digest", &command.output_digest)?;
        if let Some(output_ref) = command.output_ref.as_deref() {
            require_project_relative_ref("verification output ref", output_ref)?;
        }
    }
    Ok(())
}

fn require_capacity(label: &str, current: usize, maximum: usize) -> Result<()> {
    if current >= maximum {
        return invalid_transition(&format!("{label} reached its limit of {maximum}"));
    }
    Ok(())
}

fn validate_reference_ids(label: &str, references: &[String]) -> Result<()> {
    if references.len() > MAX_GOVERNED_REFERENCES {
        return invalid_transition(&format!(
            "{label} must contain at most {MAX_GOVERNED_REFERENCES} entries"
        ));
    }
    for reference in references {
        require_bounded_text(label, reference, MAX_GOVERNED_REFERENCE_BYTES)?;
    }
    Ok(())
}

fn require_project_relative_ref(label: &str, value: &str) -> Result<()> {
    require_bounded_text(label, value, MAX_GOVERNED_REFERENCE_BYTES)?;
    let path = Path::new(value);
    if path.is_absolute()
        || path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return invalid_transition(&format!(
            "{label} must be a project-local relative reference"
        ));
    }
    Ok(())
}

fn require_sha256_digest(label: &str, value: &str) -> Result<()> {
    let Some(hex) = value.strip_prefix("sha256:") else {
        return invalid_transition(&format!("{label} must use the sha256:<hex> format"));
    };
    if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return invalid_transition(&format!(
            "{label} must contain exactly 64 hexadecimal SHA-256 characters"
        ));
    }
    Ok(())
}

fn require_actor(actor: &GovernedActor, expected: GovernedActorKind) -> Result<()> {
    if actor.kind != expected {
        return invalid_transition(&format!(
            "actor kind {:?} cannot perform {:?} transition",
            actor.kind, expected
        ));
    }
    require_text("actor id", &actor.id)
}

fn require_text(label: &str, value: &str) -> Result<()> {
    require_bounded_text(label, value, MAX_REASON_BYTES)
}

fn require_bounded_text(label: &str, value: &str, max_bytes: usize) -> Result<()> {
    if value.trim().is_empty() || value.contains('\0') || value.len() > max_bytes {
        return invalid_transition(&format!(
            "{label} must be nonblank, NUL-free, and at most {max_bytes} bytes"
        ));
    }
    Ok(())
}

fn invalid_transition<T>(message: &str) -> Result<T> {
    Err(GovernedTaskStateError::InvalidTransition(message.to_string()).into())
}

fn new_record_id(prefix: &str) -> GovernedRecordId {
    GovernedRecordId::try_new(format!("{prefix}-{}", Uuid::new_v4()))
        .expect("generated governed record UUID must be valid")
}

fn new_event(
    revision: u64,
    kind: GovernedTaskEventKind,
    actor: GovernedActor,
    detail: String,
    created_at: &str,
) -> GovernedTaskEvent {
    GovernedTaskEvent {
        id: new_record_id("event"),
        revision,
        kind,
        actor,
        detail,
        created_at: created_at.to_string(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Arc, Barrier};

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use impulse_ops::governed_task::{
        ApprovalPolicy, GovernedCommandEvidence, GovernedTaskMutation, GovernedTaskMutationRequest,
        GovernedTaskRegistration, GovernedVerificationInput, OperatorDecisionInput,
        PromiseClaimedStatus, PromiseEvidencedStatus, SupervisorVerdictInput,
        WorkerCompletionClaimInput,
    };
    use tempfile::TempDir;

    use super::*;

    pub(crate) fn actor(kind: GovernedActorKind, id: &str) -> GovernedActor {
        GovernedActor {
            kind,
            id: id.to_string(),
        }
    }

    fn test_shared_config_digest() -> SharedRepositoryConfigPin {
        SharedRepositoryConfigPin::Recorded(
            impulse_ops::governed_task::SharedRepositoryConfigDigest::current(
                digest('d'),
                None,
                None,
            ),
        )
    }

    fn digest(character: char) -> String {
        format!("sha256:{}", character.to_string().repeat(64))
    }

    // Shared with `state::memory_candidate::tests` (ADR-0020): reaching an
    // accepted governed run is the only way to obtain a real memory candidate,
    // and CLAUDE.md forbids duplicating the factory.
    pub(crate) fn state() -> (TempDir, Arc<State>) {
        let root = TempDir::new().unwrap();
        let base = root.path().join("impulse-test");
        std::fs::create_dir_all(base.join(".impulse")).unwrap();
        let state = Arc::new(State::new(base.join(".impulse")).unwrap());
        (root, state)
    }

    #[test]
    fn empty_ledger_validation_does_not_require_storage_parent() {
        let root = TempDir::new().unwrap();
        let storage = Storage::new(root.path().join("not-created").join(".impulse"));

        GovernedTaskLedger::default().validate(&storage).unwrap();
    }

    #[test]
    fn bare_relative_storage_uses_current_directory_as_project_root() {
        let storage = Storage::new(PathBuf::from(".impulse"));
        let expected = std::env::current_dir().unwrap().canonicalize().unwrap();

        assert_eq!(canonical_governed_project_root(&storage).unwrap(), expected);
        assert_eq!(
            governed_project_id_for_storage(&storage),
            impulse_ops::sanitize_id(
                &expected
                    .file_name()
                    .expect("current directory has a final component")
                    .to_string_lossy()
            )
        );
    }

    #[test]
    fn absolute_parentless_storage_preserves_its_root() {
        let root = std::env::current_dir()
            .unwrap()
            .canonicalize()
            .unwrap()
            .ancestors()
            .last()
            .expect("absolute current directory has a filesystem root")
            .to_path_buf();
        let storage = Storage::new(root.clone());

        assert_eq!(governed_project_root(&storage), root);
    }

    fn registration(state: &State, request_id: &str) -> GovernedTaskRegistration {
        let root = state.storage().base_path().parent().unwrap();
        GovernedTaskRegistration::builder(
            request_id,
            format!("task-{request_id}"),
            "impulse-test",
            root.display().to_string(),
            "Ship governed task truth",
            "worker-1",
            "codex",
        )
        .approval_policy(ApprovalPolicy::OperatorRequired)
        .build()
        .unwrap()
    }

    pub(crate) fn mutation(
        task: &GovernedTaskRun,
        request_id: &str,
        mutation: GovernedTaskMutation,
    ) -> GovernedTaskMutationRequest {
        GovernedTaskMutationRequest {
            request_id: GovernedRequestId::try_new(request_id).unwrap(),
            project_id: task.project_id.clone(),
            task_id: task.id.clone(),
            expected_revision: task.revision,
            mutation,
            fencing_generation: None,
        }
    }

    fn rewrite_persisted_ledger(state: &State, mutate: impl FnOnce(&mut serde_json::Value)) {
        let path = state.storage().path(GOVERNED_TASKS_FILE);
        let mut ledger: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        mutate(&mut ledger);
        std::fs::write(path, serde_json::to_vec_pretty(&ledger).unwrap()).unwrap();
    }

    fn rewrite_persisted_candidate_ledger(
        state: &State,
        mutate: impl FnOnce(&mut serde_json::Value),
    ) {
        let path = state
            .storage()
            .path(crate::state::memory_candidate::memory_candidates_file());
        let mut ledger: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        mutate(&mut ledger);
        std::fs::write(path, serde_json::to_vec_pretty(&ledger).unwrap()).unwrap();
    }

    fn reload_error(base: std::path::PathBuf, expectation: &str) -> anyhow::Error {
        match State::new(base) {
            Ok(_) => panic!("{expectation}"),
            Err(error) => error,
        }
    }

    pub(crate) fn claim(
        state: &State,
        task: &GovernedTaskRun,
        request_id: &str,
    ) -> GovernedTaskRun {
        let request = mutation(
            task,
            request_id,
            GovernedTaskMutation::SubmitClaim {
                claim: WorkerCompletionClaimInput {
                    actor: actor(GovernedActorKind::Worker, "worker-1"),
                    summary: "implementation complete".into(),
                    subject_revision: "abc123".into(),
                    artifact_ids: vec!["artifact-1".into()],
                    diff_ref: Some("diffs/abc123.patch".into()),
                },
            },
        );
        state.mutate_governed_task(request).unwrap()
    }

    pub(crate) fn verify(
        state: &State,
        task: &GovernedTaskRun,
        request_id: &str,
        outcome: GovernedVerificationOutcome,
    ) -> GovernedTaskRun {
        let success = outcome == GovernedVerificationOutcome::Passed;
        state
            .mutate_governed_task(mutation(
                task,
                request_id,
                GovernedTaskMutation::RecordVerification {
                    verification: GovernedVerificationInput {
                        actor: actor(GovernedActorKind::Verifier, "cargo-gate"),
                        claim_id: task.latest_claim().unwrap().id.clone(),
                        subject_revision: task.latest_claim().unwrap().subject_revision.clone(),
                        policy: "workspace-default".into(),
                        outcome,
                        commands: vec![GovernedCommandEvidence {
                            name: "tests".into(),
                            executable: "cargo".into(),
                            redacted_args: vec!["test".into()],
                            command_digest: digest('a'),
                            exit_code: Some(if success { 0 } else { 1 }),
                            success,
                            output_digest: digest('b'),
                            output_ref: Some("evidence/tests.log".into()),
                            output_bytes: 42,
                            output_truncated: false,
                        }],
                        artifact_ids: vec![],
                        notes: None,
                    },
                },
            ))
            .unwrap()
    }

    pub(crate) fn recommend_accept(
        state: &State,
        task: &GovernedTaskRun,
        request_id: &str,
    ) -> GovernedTaskRun {
        state
            .mutate_governed_task(mutation(
                task,
                request_id,
                GovernedTaskMutation::RecordSupervisorVerdict {
                    verdict: SupervisorVerdictInput {
                        actor: actor(GovernedActorKind::Supervisor, "supervisor-1"),
                        verification_id: task.latest_verification().unwrap().id.clone(),
                        verdict: SupervisorVerdictKind::RecommendAccept,
                        rationale: "evidence satisfies acceptance criteria".into(),
                    },
                },
            ))
            .unwrap()
    }

    fn operator_decide(
        state: &State,
        task: &GovernedTaskRun,
        request_id: &str,
        decision: OperatorDecisionKind,
    ) -> GovernedTaskRun {
        state
            .mutate_governed_task(mutation(
                task,
                request_id,
                GovernedTaskMutation::RecordOperatorDecision {
                    decision: OperatorDecisionInput {
                        actor: actor(GovernedActorKind::Operator, "james"),
                        supervisor_verdict_id: task.latest_supervisor_verdict().unwrap().id.clone(),
                        decision,
                        rationale: "decided from operator surface".into(),
                    },
                },
            ))
            .unwrap()
    }

    pub(crate) fn accept_run(state: &State, suffix: &str) -> GovernedTaskRun {
        let registered = state
            .register_governed_task(registration(state, &format!("register-{suffix}")))
            .unwrap();
        let running = state
            .mutate_governed_task(mutation(
                &registered,
                &format!("running-{suffix}"),
                GovernedTaskMutation::MarkRunning {
                    actor: actor(GovernedActorKind::System, "desktop"),
                },
            ))
            .unwrap();
        let claimed = claim(state, &running, &format!("claim-{suffix}"));
        let verified = verify(
            state,
            &claimed,
            &format!("verify-{suffix}"),
            GovernedVerificationOutcome::Passed,
        );
        let judged = recommend_accept(state, &verified, &format!("review-{suffix}"));
        operator_decide(
            state,
            &judged,
            &format!("approve-{suffix}"),
            OperatorDecisionKind::Approve,
        )
    }

    #[test]
    fn full_flow_requires_distinct_claim_verification_judgment_and_operator_decision() {
        let (_root, state) = state();
        let registered = state
            .register_governed_task(registration(&state, "register-1"))
            .unwrap();
        let running = state
            .mutate_governed_task(mutation(
                &registered,
                "running-1",
                GovernedTaskMutation::MarkRunning {
                    actor: actor(GovernedActorKind::System, "desktop"),
                },
            ))
            .unwrap();
        let claimed = claim(&state, &running, "claim-1");
        assert_eq!(
            claimed.review_state,
            GovernedReviewState::AwaitingVerification
        );
        let claim_id = claimed.latest_claim().unwrap().id.clone();
        let verified = state
            .mutate_governed_task(mutation(
                &claimed,
                "verify-1",
                GovernedTaskMutation::RecordVerification {
                    verification: GovernedVerificationInput {
                        actor: actor(GovernedActorKind::Verifier, "cargo-gate"),
                        claim_id,
                        subject_revision: "abc123".into(),
                        policy: "workspace-default".into(),
                        outcome: GovernedVerificationOutcome::Passed,
                        commands: vec![GovernedCommandEvidence {
                            name: "tests".into(),
                            executable: "cargo".into(),
                            redacted_args: vec!["test".into()],
                            command_digest: digest('a'),
                            exit_code: Some(0),
                            success: true,
                            output_digest: digest('b'),
                            output_ref: Some("evidence/tests.log".into()),
                            output_bytes: 42,
                            output_truncated: false,
                        }],
                        artifact_ids: vec![],
                        notes: None,
                    },
                },
            ))
            .unwrap();
        let verification_id = verified.latest_verification().unwrap().id.clone();
        let judged = state
            .mutate_governed_task(mutation(
                &verified,
                "supervisor-1",
                GovernedTaskMutation::RecordSupervisorVerdict {
                    verdict: SupervisorVerdictInput {
                        actor: actor(GovernedActorKind::Supervisor, "supervisor-1"),
                        verification_id,
                        verdict: SupervisorVerdictKind::RecommendAccept,
                        rationale: "evidence satisfies acceptance criteria".into(),
                    },
                },
            ))
            .unwrap();
        assert_eq!(judged.review_state, GovernedReviewState::AwaitingOperator);
        let supervisor_id = judged.latest_supervisor_verdict().unwrap().id.clone();
        let accepted = state
            .mutate_governed_task(mutation(
                &judged,
                "operator-1",
                GovernedTaskMutation::RecordOperatorDecision {
                    decision: OperatorDecisionInput {
                        actor: actor(GovernedActorKind::Operator, "james"),
                        supervisor_verdict_id: supervisor_id,
                        decision: OperatorDecisionKind::Approve,
                        rationale: "approved from operator surface".into(),
                    },
                },
            ))
            .unwrap();

        assert!(accepted.is_accepted());
        assert_eq!(accepted.revision, 5);
        assert_eq!(accepted.events.len(), 6);
        let candidates = state
            .list_accepted_run_memory_candidates("impulse-test")
            .unwrap();
        assert_eq!(candidates.len(), 1);
        let candidate = &candidates[0];
        assert_eq!(candidate.governed_task_id, accepted.id);
        assert_eq!(candidate.accepted_task_revision, accepted.revision);
        assert_eq!(
            candidate.operator_decision_id,
            accepted.operator_decisions.last().unwrap().id
        );
        assert!(!candidate
            .proposed_summary
            .contains("implementation complete"));
        assert!(!candidate
            .proposed_summary
            .contains("evidence satisfies acceptance criteria"));
    }

    #[test]
    fn accepted_candidate_is_replay_safe_restart_repaired_and_never_mutates_memory() {
        let (_root, state) = state();
        let genome_path = state.storage().path("GENOME.md");
        let history_path = state.storage().path("HISTORY.jsonl");
        let genome_before = b"# Genome\n\nOperator curated only.\n";
        let history_before = b"{\"session_id\":\"existing\"}\n";
        std::fs::write(&genome_path, genome_before).unwrap();
        std::fs::write(&history_path, history_before).unwrap();

        let registered = state
            .register_governed_task(registration(&state, "register-candidate-replay"))
            .unwrap();
        let running = state
            .mutate_governed_task(mutation(
                &registered,
                "running-candidate-replay",
                GovernedTaskMutation::MarkRunning {
                    actor: actor(GovernedActorKind::System, "desktop"),
                },
            ))
            .unwrap();
        let claimed = claim(&state, &running, "claim-candidate-replay");
        let verified = verify(
            &state,
            &claimed,
            "verify-candidate-replay",
            GovernedVerificationOutcome::Passed,
        );
        let judged = recommend_accept(&state, &verified, "review-candidate-replay");
        let approval = mutation(
            &judged,
            "approve-candidate-replay",
            GovernedTaskMutation::RecordOperatorDecision {
                decision: OperatorDecisionInput {
                    actor: actor(GovernedActorKind::Operator, "james"),
                    supervisor_verdict_id: judged.latest_supervisor_verdict().unwrap().id.clone(),
                    decision: OperatorDecisionKind::Approve,
                    rationale: "candidate may be reviewed, not promoted".into(),
                },
            },
        );
        let accepted = state.mutate_governed_task(approval.clone()).unwrap();
        let first = state
            .list_accepted_run_memory_candidates("impulse-test")
            .unwrap();
        assert_eq!(first.len(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mode = std::fs::metadata(
                state
                    .storage()
                    .path(crate::state::memory_candidate::memory_candidates_file()),
            )
            .unwrap()
            .permissions()
            .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "candidate ledger must remain owner-only");
        }

        let replay = state.mutate_governed_task(approval).unwrap();
        assert_eq!(replay, accepted);
        let after_replay = state
            .list_accepted_run_memory_candidates("impulse-test")
            .unwrap();
        assert_eq!(after_replay, first);
        assert_eq!(std::fs::read(&genome_path).unwrap(), genome_before);
        assert_eq!(std::fs::read(&history_path).unwrap(), history_before);

        let base = state.storage().base_path().to_path_buf();
        state
            .storage()
            .write_private_json(
                crate::state::memory_candidate::memory_candidates_file(),
                &serde_json::json!({"schema_version": 1, "candidates": {}}),
            )
            .unwrap();
        drop(state);

        let reloaded = State::new(base).unwrap();
        let repaired = reloaded
            .list_accepted_run_memory_candidates("impulse-test")
            .unwrap();
        assert_eq!(repaired, first);
        assert_eq!(std::fs::read(genome_path).unwrap(), genome_before);
        assert_eq!(std::fs::read(history_path).unwrap(), history_before);
    }

    #[test]
    fn operator_rejection_never_creates_a_memory_candidate() {
        let (_root, state) = state();
        let registered = state
            .register_governed_task(registration(&state, "register-candidate-reject"))
            .unwrap();
        let running = state
            .mutate_governed_task(mutation(
                &registered,
                "running-candidate-reject",
                GovernedTaskMutation::MarkRunning {
                    actor: actor(GovernedActorKind::System, "desktop"),
                },
            ))
            .unwrap();
        let claimed = claim(&state, &running, "claim-candidate-reject");
        let verified = verify(
            &state,
            &claimed,
            "verify-candidate-reject",
            GovernedVerificationOutcome::Passed,
        );
        let judged = recommend_accept(&state, &verified, "review-candidate-reject");
        let rejected = operator_decide(
            &state,
            &judged,
            "reject-candidate",
            OperatorDecisionKind::Reject,
        );

        assert_eq!(rejected.review_state, GovernedReviewState::Rejected);
        assert!(state
            .list_accepted_run_memory_candidates("impulse-test")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn memory_candidate_reload_rejects_tampered_projection() {
        let (_root, state) = state();
        let accepted = accept_run(&state, "candidate-tamper");
        let candidate = state
            .list_accepted_run_memory_candidates("impulse-test")
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(candidate.governed_task_id, accepted.id);
        let candidate_id = candidate.id.to_string();
        rewrite_persisted_candidate_ledger(&state, |ledger| {
            ledger["candidates"][candidate_id.as_str()]["proposed_summary"] =
                serde_json::Value::String("tampered but structurally valid summary".to_string());
        });

        let error = reload_error(
            state.storage().base_path().to_path_buf(),
            "tampered candidate projection must fail closed",
        );
        assert!(format!("{error:#}").contains("does not match its accepted governed-task source"));
    }

    #[test]
    fn memory_candidate_reload_rejects_orphan_projection() {
        let (_root, state) = state();
        accept_run(&state, "candidate-orphan");
        rewrite_persisted_ledger(&state, |ledger| {
            ledger["tasks"] = serde_json::json!({});
            ledger["processed_requests"] = serde_json::json!({});
        });

        let error = reload_error(
            state.storage().base_path().to_path_buf(),
            "orphan candidate projection must fail closed",
        );
        assert!(format!("{error:#}").contains("is orphaned from accepted governed-task truth"));
    }

    #[test]
    fn accepted_task_is_terminal_and_cannot_orphan_its_candidate_by_later_rejection() {
        let (_root, state) = state();
        let accepted = accept_run(&state, "candidate-terminal");
        let before = state
            .list_accepted_run_memory_candidates("impulse-test")
            .unwrap();
        assert_eq!(before.len(), 1);

        let error = state
            .mutate_governed_task(mutation(
                &accepted,
                "reject-after-accept",
                GovernedTaskMutation::RecordOperatorDecision {
                    decision: OperatorDecisionInput {
                        actor: actor(GovernedActorKind::Operator, "james"),
                        supervisor_verdict_id: accepted
                            .latest_supervisor_verdict()
                            .unwrap()
                            .id
                            .clone(),
                        decision: OperatorDecisionKind::Reject,
                        rationale: "attempt to reverse terminal acceptance".into(),
                    },
                },
            ))
            .unwrap_err();
        assert!(error
            .to_string()
            .contains("operator decision requires awaiting-operator state"));
        assert_eq!(
            state
                .list_accepted_run_memory_candidates("impulse-test")
                .unwrap(),
            before
        );

        let reloaded = State::new(state.storage().base_path().to_path_buf()).unwrap();
        assert_eq!(
            reloaded
                .list_accepted_run_memory_candidates("impulse-test")
                .unwrap(),
            before
        );
    }

    #[test]
    fn runtime_exit_does_not_change_review_state_and_state_survives_reload() {
        let (_root, state) = state();
        let registered = state
            .register_governed_task(registration(&state, "register-restart"))
            .unwrap();
        let running = state
            .mutate_governed_task(mutation(
                &registered,
                "running-restart",
                GovernedTaskMutation::MarkRunning {
                    actor: actor(GovernedActorKind::System, "desktop"),
                },
            ))
            .unwrap();
        let exited = state
            .mutate_governed_task(mutation(
                &running,
                "exit-restart",
                GovernedTaskMutation::MarkRuntimeExited {
                    actor: actor(GovernedActorKind::System, "desktop"),
                    reason: None,
                    exit_kind: Default::default(),
                },
            ))
            .unwrap();
        assert_eq!(exited.review_state, GovernedReviewState::AwaitingClaim);
        let base = state.storage().base_path().to_path_buf();
        drop(state);

        let reloaded = State::new(base).unwrap();
        let recovered = reloaded
            .get_governed_task("impulse-test", &exited.id)
            .unwrap()
            .unwrap();
        assert_eq!(recovered, exited);
    }

    #[cfg(unix)]
    #[test]
    fn governed_ledger_is_owner_only_after_registration_and_mutation() {
        let (_root, state) = state();
        let registered = state
            .register_governed_task(registration(&state, "register-private-ledger"))
            .unwrap();
        let ledger_path = state.storage().path(GOVERNED_TASKS_FILE);
        assert_eq!(
            std::fs::metadata(&ledger_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        std::fs::set_permissions(&ledger_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        state
            .mutate_governed_task(mutation(
                &registered,
                "running-private-ledger",
                GovernedTaskMutation::MarkRunning {
                    actor: actor(GovernedActorKind::System, "desktop"),
                },
            ))
            .unwrap();
        assert_eq!(
            std::fs::metadata(ledger_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn stale_revision_and_replayed_request_are_safe() {
        let (_root, state) = state();
        let registered = state
            .register_governed_task(registration(&state, "register-cas"))
            .unwrap();
        let request = mutation(
            &registered,
            "running-cas",
            GovernedTaskMutation::MarkRunning {
                actor: actor(GovernedActorKind::System, "desktop"),
            },
        );
        let running = state.mutate_governed_task(request.clone()).unwrap();
        let replay = state.mutate_governed_task(request.clone()).unwrap();
        assert_eq!(replay.revision, running.revision);

        let collision = mutation(
            &registered,
            "running-cas",
            GovernedTaskMutation::MarkLaunchFailed {
                actor: actor(GovernedActorKind::System, "desktop"),
                reason: "different operation with a reused request id".into(),
            },
        );
        let collision_error = state
            .mutate_governed_task(collision)
            .unwrap_err()
            .to_string();
        assert!(collision_error.contains("different payload"));

        let mut stale = mutation(
            &running,
            "exit-cas",
            GovernedTaskMutation::MarkRuntimeExited {
                actor: actor(GovernedActorKind::System, "desktop"),
                reason: None,
                exit_kind: Default::default(),
            },
        );
        stale.expected_revision = 0;
        let error = state.mutate_governed_task(stale).unwrap_err().to_string();
        assert!(error.contains("revision conflict"));
        assert_eq!(
            state
                .get_governed_task("impulse-test", &running.id)
                .unwrap()
                .unwrap()
                .revision,
            1
        );

        let exited = state
            .mutate_governed_task(mutation(
                &running,
                "exit-after-replay",
                GovernedTaskMutation::MarkRuntimeExited {
                    actor: actor(GovernedActorKind::System, "desktop"),
                    reason: None,
                    exit_kind: Default::default(),
                },
            ))
            .unwrap();
        let mut late_request = request;
        late_request.expected_revision = exited.revision;
        let late_replay = state.mutate_governed_task(late_request).unwrap();
        assert_eq!(late_replay, exited);
        assert_eq!(late_replay.events.len(), 3);
    }

    #[test]
    fn failed_verification_cannot_be_recommended_for_acceptance() {
        let (_root, state) = state();
        let registered = state
            .register_governed_task(registration(&state, "register-failed-gate"))
            .unwrap();
        let running = state
            .mutate_governed_task(mutation(
                &registered,
                "running-failed-gate",
                GovernedTaskMutation::MarkRunning {
                    actor: actor(GovernedActorKind::System, "desktop"),
                },
            ))
            .unwrap();
        let claimed = claim(&state, &running, "claim-failed-gate");
        let failed = verify(
            &state,
            &claimed,
            "verify-failed-gate",
            GovernedVerificationOutcome::Failed,
        );

        let request = mutation(
            &failed,
            "supervisor-failed-gate",
            GovernedTaskMutation::RecordSupervisorVerdict {
                verdict: SupervisorVerdictInput {
                    actor: actor(GovernedActorKind::Supervisor, "supervisor-1"),
                    verification_id: failed.latest_verification().unwrap().id.clone(),
                    verdict: SupervisorVerdictKind::RecommendAccept,
                    rationale: "attempt to accept failed evidence".into(),
                },
            },
        );
        let error = state.mutate_governed_task(request).unwrap_err().to_string();

        assert!(error.contains("passing verification"));
        assert_eq!(
            state
                .get_governed_task("impulse-test", &failed.id)
                .unwrap()
                .unwrap()
                .review_state,
            GovernedReviewState::VerificationFailed
        );
    }

    #[test]
    fn full_and_paged_listings_agree_on_tasks_with_the_same_timestamp() {
        let (_root, state) = state();
        for request_id in ["tie-a", "tie-b", "tie-c", "later"] {
            state
                .register_governed_task(registration(&state, request_id))
                .unwrap();
        }
        {
            // Registration stamps nanoseconds, so make the tie by hand, the way
            // an imported or hand-built ledger could hold one.
            let mut ledger = state.governed_tasks.lock().unwrap();
            for task in ledger.tasks.values_mut() {
                task.created_at = if task.id.as_str() == "task-later" {
                    "2026-12-02T00:00:00Z".to_string()
                } else {
                    "2026-12-01T00:00:00Z".to_string()
                };
            }
        }
        let ids = |tasks: &[GovernedTaskRun]| {
            tasks
                .iter()
                .map(|task| task.id.as_str().to_string())
                .collect::<Vec<_>>()
        };
        let full = state.list_governed_tasks("impulse-test").unwrap();
        assert_eq!(
            ids(&full),
            ["task-later", "task-tie-c", "task-tie-b", "task-tie-a"]
        );

        let mut paged = Vec::new();
        let mut cursor = None;
        loop {
            let page = state
                .list_governed_tasks_page(
                    &impulse_ops::task_listing::ListGovernedTasksPageRequest {
                        project_id: "impulse-test".to_string(),
                        cursor: cursor.take(),
                        limit: Some(1),
                    },
                )
                .unwrap();
            paged.extend(page.tasks);
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        assert_eq!(ids(&paged), ids(&full));
        assert!(state
            .list_governed_tasks_page(&impulse_ops::task_listing::ListGovernedTasksPageRequest {
                project_id: "another-project".to_string(),
                cursor: None,
                limit: None,
            })
            .unwrap_err()
            .to_string()
            .contains("project mismatch"));
    }

    #[test]
    fn wrong_project_requests_fail_without_creating_or_mutating_tasks() {
        let (_root, state) = state();
        let mut wrong_registration = registration(&state, "register-wrong-project");
        wrong_registration.project_id = "another-project".to_string();
        let error = state
            .register_governed_task(wrong_registration)
            .unwrap_err()
            .to_string();
        assert!(error.contains("project mismatch"));
        assert!(state
            .list_governed_tasks("impulse-test")
            .unwrap()
            .is_empty());

        let registered = state
            .register_governed_task(registration(&state, "register-project-scope"))
            .unwrap();
        assert!(state
            .get_governed_task("another-project", &registered.id)
            .unwrap_err()
            .to_string()
            .contains("project mismatch"));
        assert!(state
            .list_governed_tasks("another-project")
            .unwrap_err()
            .to_string()
            .contains("project mismatch"));

        let mut wrong_mutation = mutation(
            &registered,
            "running-wrong-project",
            GovernedTaskMutation::MarkRunning {
                actor: actor(GovernedActorKind::System, "desktop"),
            },
        );
        wrong_mutation.project_id = "another-project".to_string();
        assert!(state
            .mutate_governed_task(wrong_mutation)
            .unwrap_err()
            .to_string()
            .contains("project mismatch"));
        let unchanged = state
            .get_governed_task("impulse-test", &registered.id)
            .unwrap()
            .unwrap();
        assert_eq!(unchanged.revision, 0);
        assert_eq!(unchanged.events.len(), 1);
    }

    /// ADR-0025 rule 1: once `.impulse/project.json` exists, a request may
    /// name the project by its minted id or its folder-name id; records are
    /// still stored under the folder-name id, and anything else is refused
    /// with both accepted values named.
    #[test]
    fn minted_and_folder_name_project_ids_are_both_accepted() {
        let (_root, state) = state();
        // Before the identity exists, only the folder-name id is accepted.
        assert!(state.project_identity().is_none());
        let minted_before = "019b4a3e-8c2d-7f10-9a6b-0123456789ab";
        assert!(state
            .list_governed_tasks(minted_before)
            .unwrap_err()
            .to_string()
            .contains("project mismatch"));

        let identity = state.ensure_project_identity().unwrap();
        let minted = identity.project_id().as_str().to_string();
        assert_eq!(identity.legacy_id(), "impulse-test");

        let mut by_minted = registration(&state, "register-by-minted-id");
        by_minted.project_id = minted.clone();
        let registered = state.register_governed_task(by_minted.clone()).unwrap();
        assert_eq!(registered.project_id, "impulse-test");
        // A retry naming the project the other way is the same request.
        let mut by_legacy = by_minted;
        by_legacy.project_id = "impulse-test".to_string();
        let replayed = state.register_governed_task(by_legacy).unwrap();
        assert_eq!(replayed.id, registered.id);
        assert_eq!(replayed.revision, registered.revision);

        for id in [minted.as_str(), "impulse-test"] {
            assert_eq!(state.list_governed_tasks(id).unwrap().len(), 1);
            // The paged listing (v12) accepts either id and echoes the
            // storage id.
            let page = state
                .list_governed_tasks_page(
                    &impulse_ops::task_listing::ListGovernedTasksPageRequest {
                        project_id: id.to_string(),
                        cursor: None,
                        limit: None,
                    },
                )
                .unwrap();
            assert_eq!(page.project_id, "impulse-test");
            assert_eq!(page.tasks.len(), 1);
            assert!(state
                .get_governed_task(id, &registered.id)
                .unwrap()
                .is_some());
        }

        let mut running = mutation(
            &registered,
            "running-by-minted-id",
            GovernedTaskMutation::MarkRunning {
                actor: actor(GovernedActorKind::System, "desktop"),
            },
        );
        running.project_id = minted.clone();
        let mutated = state.mutate_governed_task(running.clone()).unwrap();
        assert_eq!(mutated.project_id, "impulse-test");
        assert_eq!(mutated.revision, 1);
        // Replayed with the folder-name id: same receipt, no second event.
        running.project_id = "impulse-test".to_string();
        let replayed = state.mutate_governed_task(running).unwrap();
        assert_eq!(replayed.revision, 1);

        // The ledger on disk reloads: stored records carry the folder-name id.
        let reopened = State::new(state.storage().base_path().to_path_buf()).unwrap();
        assert_eq!(reopened.project_identity(), Some(identity.clone()));
        assert_eq!(reopened.list_governed_tasks(&minted).unwrap().len(), 1);

        let error = state
            .list_governed_tasks("another-project")
            .unwrap_err()
            .to_string();
        assert!(error.contains("project mismatch"), "{error}");
        assert!(error.contains("`impulse-test`"), "{error}");
        assert!(error.contains(&minted), "{error}");
        assert!(state
            .list_governed_tasks(minted_before)
            .unwrap_err()
            .to_string()
            .contains("project mismatch"));
    }

    /// `State::new` (every direct-mode command) only reads the identity file.
    #[test]
    fn opening_state_never_creates_the_project_identity() {
        let (_root, state) = state();
        let path = crate::state::project_identity::identity_path(state.storage().base_path());
        assert!(!path.exists());
        let _ = state.list_governed_tasks("impulse-test").unwrap();
        let _ = state
            .memory_candidate_review_snapshot("impulse-test")
            .unwrap();
        let reopened = State::new(state.storage().base_path().to_path_buf()).unwrap();
        assert!(reopened.project_identity().is_none());
        assert!(!path.exists());

        // A corrupt file does not stop `State::new`; only the folder-name id
        // is accepted then, and the file is left alone.
        std::fs::write(&path, b"{oops").unwrap();
        let with_corrupt = State::new(state.storage().base_path().to_path_buf()).unwrap();
        assert!(with_corrupt.project_identity().is_none());
        assert!(with_corrupt.ensure_project_identity().is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{oops");
    }

    #[test]
    fn inconclusive_or_malformed_verification_cannot_advance_review() {
        let (_root, state) = state();
        let registered = state
            .register_governed_task(registration(&state, "register-evidence-boundary"))
            .unwrap();
        let running = state
            .mutate_governed_task(mutation(
                &registered,
                "running-evidence-boundary",
                GovernedTaskMutation::MarkRunning {
                    actor: actor(GovernedActorKind::System, "desktop"),
                },
            ))
            .unwrap();
        let claimed = claim(&state, &running, "claim-evidence-boundary");

        let malformed_cases = [
            GovernedCommandEvidence {
                name: "path traversal".into(),
                executable: "cargo".into(),
                redacted_args: vec!["test".into()],
                command_digest: digest('a'),
                exit_code: Some(0),
                success: true,
                output_digest: digest('b'),
                output_ref: Some("../secret.log".into()),
                output_bytes: 1,
                output_truncated: false,
            },
            GovernedCommandEvidence {
                name: "contradictory exit".into(),
                executable: "cargo".into(),
                redacted_args: vec!["test".into()],
                command_digest: digest('a'),
                exit_code: Some(1),
                success: true,
                output_digest: digest('b'),
                output_ref: None,
                output_bytes: 1,
                output_truncated: false,
            },
            GovernedCommandEvidence {
                name: "invalid digest".into(),
                executable: "cargo".into(),
                redacted_args: vec!["test".into()],
                command_digest: "not-a-digest".into(),
                exit_code: Some(0),
                success: true,
                output_digest: digest('b'),
                output_ref: None,
                output_bytes: 1,
                output_truncated: false,
            },
        ];
        for (index, command) in malformed_cases.into_iter().enumerate() {
            let request = mutation(
                &claimed,
                &format!("verify-malformed-{index}"),
                GovernedTaskMutation::RecordVerification {
                    verification: GovernedVerificationInput {
                        actor: actor(GovernedActorKind::Verifier, "cargo-gate"),
                        claim_id: claimed.latest_claim().unwrap().id.clone(),
                        subject_revision: claimed.latest_claim().unwrap().subject_revision.clone(),
                        policy: "workspace-default".into(),
                        outcome: GovernedVerificationOutcome::Passed,
                        commands: vec![command],
                        artifact_ids: Vec::new(),
                        notes: None,
                    },
                },
            );
            assert!(state.mutate_governed_task(request).is_err());
        }
        let after_rejections = state
            .get_governed_task("impulse-test", &claimed.id)
            .unwrap()
            .unwrap();
        assert_eq!(after_rejections.revision, claimed.revision);
        assert!(after_rejections.verifications.is_empty());

        let inconclusive = verify(
            &state,
            &after_rejections,
            "verify-inconclusive",
            GovernedVerificationOutcome::Inconclusive,
        );
        assert_eq!(
            inconclusive.review_state,
            GovernedReviewState::VerificationFailed
        );
        assert!(state
            .mutate_governed_task(mutation(
                &inconclusive,
                "supervisor-inconclusive",
                GovernedTaskMutation::RecordSupervisorVerdict {
                    verdict: SupervisorVerdictInput {
                        actor: actor(GovernedActorKind::Supervisor, "supervisor-1"),
                        verification_id: inconclusive.latest_verification().unwrap().id.clone(),
                        verdict: SupervisorVerdictKind::RecommendAccept,
                        rationale: "attempt to accept inconclusive evidence".into(),
                    },
                },
            ))
            .unwrap_err()
            .to_string()
            .contains("passing verification"));
    }

    #[test]
    fn ledger_reload_rejects_forged_accepted_state_and_mismatched_task_key() {
        let (_root, state) = state();
        let registered = state
            .register_governed_task(registration(&state, "register-corrupt-state"))
            .unwrap();
        let base = state.storage().base_path().to_path_buf();
        rewrite_persisted_ledger(&state, |ledger| {
            ledger["tasks"][registered.id.as_str()]["review_state"] =
                serde_json::Value::String("accepted".to_string());
        });
        let error = reload_error(base.clone(), "forged state must fail");
        assert!(format!("{error:#}").contains("Invalid governed task history"));

        rewrite_persisted_ledger(&state, |ledger| {
            ledger["tasks"][registered.id.as_str()]["review_state"] =
                serde_json::Value::String("awaiting_claim".to_string());
            let task = ledger["tasks"]
                .as_object_mut()
                .unwrap()
                .remove(registered.id.as_str())
                .unwrap();
            ledger["tasks"]
                .as_object_mut()
                .unwrap()
                .insert("task-forged-map-key".to_string(), task);
        });
        let error = reload_error(base, "mismatched task map key must fail");
        assert!(format!("{error:#}").contains("does not match record id"));
    }

    #[test]
    fn ledger_reload_rejects_receipt_fingerprint_or_immutable_task_corruption() {
        let (_root, state) = state();
        let registered = state
            .register_governed_task(registration(&state, "register-fingerprint-corruption"))
            .unwrap();
        let running = state
            .mutate_governed_task(mutation(
                &registered,
                "running-fingerprint-corruption",
                GovernedTaskMutation::MarkRunning {
                    actor: actor(GovernedActorKind::System, "desktop"),
                },
            ))
            .unwrap();
        let base = state.storage().base_path().to_path_buf();

        rewrite_persisted_ledger(&state, |ledger| {
            ledger["processed_requests"]["running-fingerprint-corruption"]["request_fingerprint"] =
                serde_json::Value::String(format!("sha256-v1:{}", "f".repeat(64)));
        });
        let error = reload_error(base.clone(), "changed receipt fingerprint must fail closed");
        assert!(format!("{error:#}").contains("does not match its lifecycle history"));

        state
            .storage()
            .write_private_json(
                GOVERNED_TASKS_FILE,
                &*state
                    .governed_tasks
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            )
            .unwrap();
        rewrite_persisted_ledger(&state, |ledger| {
            ledger["tasks"][running.id.as_str()]["task"] =
                serde_json::Value::String("tampered but otherwise valid task text".to_string());
        });
        let error = reload_error(base, "immutable task mutation must fail closed");
        assert!(format!("{error:#}").contains("immutable task record"));
    }

    #[test]
    fn ledger_reload_rejects_event_gaps_missing_receipts_and_malformed_evidence() {
        let (_root, state) = state();
        let registered = state
            .register_governed_task(registration(&state, "register-corrupt-history"))
            .unwrap();
        let running = state
            .mutate_governed_task(mutation(
                &registered,
                "running-corrupt-history",
                GovernedTaskMutation::MarkRunning {
                    actor: actor(GovernedActorKind::System, "desktop"),
                },
            ))
            .unwrap();
        let claimed = claim(&state, &running, "claim-corrupt-history");
        let verified = verify(
            &state,
            &claimed,
            "verify-corrupt-history",
            GovernedVerificationOutcome::Passed,
        );
        let base = state.storage().base_path().to_path_buf();

        rewrite_persisted_ledger(&state, |ledger| {
            ledger["tasks"][verified.id.as_str()]["events"]
                .as_array_mut()
                .unwrap()
                .pop();
        });
        let error = reload_error(base.clone(), "event gap must fail closed");
        assert!(format!("{error:#}").contains("contiguous events"));

        state
            .storage()
            .write_json(
                GOVERNED_TASKS_FILE,
                &*state
                    .governed_tasks
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            )
            .unwrap();
        rewrite_persisted_ledger(&state, |ledger| {
            ledger["processed_requests"] = serde_json::json!({});
        });
        let error = reload_error(base.clone(), "missing receipts must fail closed");
        assert!(format!("{error:#}").contains("receipt chain"));

        state
            .storage()
            .write_json(
                GOVERNED_TASKS_FILE,
                &*state
                    .governed_tasks
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            )
            .unwrap();
        rewrite_persisted_ledger(&state, |ledger| {
            ledger["tasks"][verified.id.as_str()]["verifications"][0]["commands"][0]
                ["command_digest"] = serde_json::Value::String("not-a-digest".to_string());
        });
        let error = reload_error(base, "malformed persisted evidence must fail closed");
        assert!(format!("{error:#}").contains("cannot be replayed"));
    }

    #[test]
    fn concurrent_operator_decisions_have_exactly_one_cas_winner() {
        let (_root, state) = state();
        let registered = state
            .register_governed_task(registration(&state, "register-race"))
            .unwrap();
        let running = state
            .mutate_governed_task(mutation(
                &registered,
                "running-race",
                GovernedTaskMutation::MarkRunning {
                    actor: actor(GovernedActorKind::System, "desktop"),
                },
            ))
            .unwrap();
        let claimed = claim(&state, &running, "claim-race");
        let verified = verify(
            &state,
            &claimed,
            "verify-race",
            GovernedVerificationOutcome::Passed,
        );
        let judged = recommend_accept(&state, &verified, "supervisor-race");
        let verdict_id = judged.latest_supervisor_verdict().unwrap().id.clone();
        let approve = mutation(
            &judged,
            "operator-race-approve",
            GovernedTaskMutation::RecordOperatorDecision {
                decision: OperatorDecisionInput {
                    actor: actor(GovernedActorKind::Operator, "operator-a"),
                    supervisor_verdict_id: verdict_id.clone(),
                    decision: OperatorDecisionKind::Approve,
                    rationale: "approve current evidence".into(),
                },
            },
        );
        let reject = mutation(
            &judged,
            "operator-race-reject",
            GovernedTaskMutation::RecordOperatorDecision {
                decision: OperatorDecisionInput {
                    actor: actor(GovernedActorKind::Operator, "operator-b"),
                    supervisor_verdict_id: verdict_id,
                    decision: OperatorDecisionKind::Reject,
                    rationale: "reject current evidence".into(),
                },
            },
        );
        let barrier = Arc::new(Barrier::new(3));
        let approve_state = Arc::clone(&state);
        let approve_barrier = Arc::clone(&barrier);
        let approve_thread = std::thread::spawn(move || {
            approve_barrier.wait();
            approve_state.mutate_governed_task(approve)
        });
        let reject_state = Arc::clone(&state);
        let reject_barrier = Arc::clone(&barrier);
        let reject_thread = std::thread::spawn(move || {
            reject_barrier.wait();
            reject_state.mutate_governed_task(reject)
        });
        barrier.wait();

        let results = [
            approve_thread.join().unwrap(),
            reject_thread.join().unwrap(),
        ];
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| result
                    .as_ref()
                    .is_err_and(|error| error.to_string().contains("revision conflict")))
                .count(),
            1
        );
        let final_task = state
            .get_governed_task("impulse-test", &judged.id)
            .unwrap()
            .unwrap();
        assert_eq!(final_task.operator_decisions.len(), 1);
        assert!(matches!(
            final_task.review_state,
            GovernedReviewState::Accepted | GovernedReviewState::Rejected
        ));
        assert_eq!(final_task.revision, judged.revision + 1);
        assert_eq!(final_task.events.len(), judged.events.len() + 1);
        let candidates = state
            .list_accepted_run_memory_candidates("impulse-test")
            .unwrap();
        assert_eq!(candidates.len(), usize::from(final_task.is_accepted()));
        if final_task.is_accepted() {
            assert_eq!(candidates[0].governed_task_id, final_task.id);
        }

        let reloaded = State::new(state.storage().base_path().to_path_buf()).unwrap();
        assert_eq!(
            reloaded
                .get_governed_task("impulse-test", &judged.id)
                .unwrap()
                .unwrap(),
            final_task
        );
        assert_eq!(
            reloaded
                .list_accepted_run_memory_candidates("impulse-test")
                .unwrap(),
            candidates
        );
    }

    // ── ADR-0018: operator authentication provenance ────────────────────

    fn operator_decide_authenticated(
        state: &State,
        task: &GovernedTaskRun,
        request_id: &str,
        authentication: OperatorAuthentication,
    ) -> GovernedTaskRun {
        state
            .mutate_governed_task_authenticated(
                mutation(
                    task,
                    request_id,
                    GovernedTaskMutation::RecordOperatorDecision {
                        decision: OperatorDecisionInput {
                            actor: actor(GovernedActorKind::Operator, "james"),
                            supervisor_verdict_id: task
                                .latest_supervisor_verdict()
                                .unwrap()
                                .id
                                .clone(),
                            decision: OperatorDecisionKind::Approve,
                            rationale: "decided from operator surface".into(),
                        },
                    },
                ),
                authentication,
            )
            .unwrap()
    }

    fn awaiting_operator(state: &State, suffix: &str) -> GovernedTaskRun {
        let registered = state
            .register_governed_task(registration(state, &format!("register-{suffix}")))
            .unwrap();
        let running = state
            .mutate_governed_task(mutation(
                &registered,
                &format!("running-{suffix}"),
                GovernedTaskMutation::MarkRunning {
                    actor: actor(GovernedActorKind::System, "desktop"),
                },
            ))
            .unwrap();
        let claimed = claim(state, &running, &format!("claim-{suffix}"));
        let verified = verify(
            state,
            &claimed,
            &format!("verify-{suffix}"),
            GovernedVerificationOutcome::Passed,
        );
        recommend_accept(state, &verified, &format!("review-{suffix}"))
    }

    #[test]
    fn mutate_governed_task_defaults_operator_decisions_to_declared_provenance() {
        let (_root, state) = state();
        let judged = awaiting_operator(&state, "declared");
        let accepted = operator_decide(
            &state,
            &judged,
            "approve-declared",
            OperatorDecisionKind::Approve,
        );

        assert_eq!(
            accepted.operator_decisions.last().unwrap().authentication,
            OperatorAuthentication::Declared,
            "a caller that does not pass connection provenance never claims authentication"
        );
    }

    #[test]
    fn authenticated_mutation_stamps_capability_provenance_on_the_decision() {
        let (_root, state) = state();
        let judged = awaiting_operator(&state, "authenticated");
        let accepted = operator_decide_authenticated(
            &state,
            &judged,
            "approve-authenticated",
            OperatorAuthentication::CapabilityAuthenticated,
        );

        let decision = accepted.operator_decisions.last().unwrap();
        assert!(decision.authentication.is_capability_authenticated());
        assert_eq!(accepted.review_state, GovernedReviewState::Accepted);

        // The stamp survives a reload, and the replayed history still
        // validates against stored truth.
        let reloaded = State::new(state.storage().base_path().to_path_buf()).unwrap();
        let stored = reloaded
            .get_governed_task("impulse-test", &accepted.id)
            .unwrap()
            .unwrap();
        assert_eq!(stored, accepted);
        assert!(stored
            .operator_decisions
            .last()
            .unwrap()
            .authentication
            .is_capability_authenticated());
    }

    #[test]
    fn client_supplied_authentication_cannot_be_smuggled_through_the_mutation_payload() {
        let (_root, state) = state();
        let judged = awaiting_operator(&state, "smuggle");

        // A client crafting the wire payload cannot assert its own provenance:
        // the field lives on the persisted record, is written by the daemon,
        // and `OperatorDecisionInput` denies unknown keys, so the attempt fails
        // before it reaches the state layer at all.
        let mut wire = serde_json::to_value(mutation(
            &judged,
            "approve-smuggle",
            GovernedTaskMutation::RecordOperatorDecision {
                decision: OperatorDecisionInput {
                    actor: actor(GovernedActorKind::Operator, "james"),
                    supervisor_verdict_id: judged.latest_supervisor_verdict().unwrap().id.clone(),
                    decision: OperatorDecisionKind::Approve,
                    rationale: "decided from operator surface".into(),
                },
            },
        ))
        .unwrap();
        let legitimate = wire.clone();
        wire["mutation"]["data"]["decision"]["authentication"] =
            serde_json::json!("capability_authenticated");
        let error = serde_json::from_value::<GovernedTaskMutationRequest>(wire).unwrap_err();
        assert!(
            format!("{error}").contains("authentication"),
            "a payload asserting its own provenance must be rejected at the boundary"
        );

        // The same request without that key is accepted, and the decision it
        // records is `Declared` because this caller passed no connection class.
        let request: GovernedTaskMutationRequest = serde_json::from_value(legitimate).unwrap();
        let accepted = state.mutate_governed_task(request).unwrap();
        assert_eq!(
            accepted.operator_decisions.last().unwrap().authentication,
            OperatorAuthentication::Declared
        );
    }

    #[test]
    fn caller_composed_evidence_never_claims_an_authenticated_operator() {
        use impulse_ops::memory_candidate::AcceptedRunSourceAssurance;

        let (_root, state) = state();
        let judged = awaiting_operator(&state, "composed");
        operator_decide_authenticated(
            &state,
            &judged,
            "approve-composed",
            OperatorAuthentication::CapabilityAuthenticated,
        );

        let candidates = state
            .list_accepted_run_memory_candidates("impulse-test")
            .unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(
            candidates[0].source_assurance,
            AcceptedRunSourceAssurance::CallerComposedEvidenceDeclaredOperator,
            "these fixtures carry no verification profile, so the evidence half is the weaker one"
        );
        assert!(!candidates[0].source_assurance.is_authenticated_operator());
    }

    /// A profiled registration, materialized directly in the ledger.
    ///
    /// The daemon's own profiled-registration path additionally proves a clean
    /// canonical Git worktree at a committed HEAD (`handle_governed_task_request`),
    /// which is out of scope here: this fixture exists to prove the *assurance
    /// mapping*, and the accepted-run chain is driven through the ordinary
    /// state API afterwards.
    fn profiled_awaiting_operator(state: &State, suffix: &str) -> GovernedTaskRun {
        let oid = "b".repeat(40);
        let root = state.storage().base_path().parent().unwrap();
        let assignment = impulse_ops::role_assignment::canonical_governed_builder_assignment();
        let registration = GovernedTaskRegistration::builder(
            format!("register-{suffix}"),
            format!("task-{suffix}"),
            "impulse-test",
            root.display().to_string(),
            "Ship governed task truth",
            "worker-1",
            "ion",
        )
        .acceptance_criteria(vec!["the committed Rust workspace passes".to_string()])
        .verification_profile(
            impulse_ops::governed_task::GovernedVerificationProfile::RustWorkspaceV1,
        )
        .initial_subject_revision(oid.clone())
        .role_assignment(assignment.clone())
        .role_compatibility(
            impulse_ops::agent_registry::AgentRegistry::builtin()
                .evaluate_role_compatibility(
                    &impulse_ops::agent_registry::AgentPlatformId::try_new("ion").unwrap(),
                    &assignment,
                )
                .unwrap(),
        )
        .build()
        .unwrap();
        let registered = state.register_governed_task(registration).unwrap();
        let running = state
            .mutate_governed_task(mutation(
                &registered,
                &format!("running-{suffix}"),
                GovernedTaskMutation::MarkRunning {
                    actor: actor(GovernedActorKind::System, "desktop"),
                },
            ))
            .unwrap();
        let claimed = state
            .mutate_governed_task(mutation(
                &running,
                &format!("claim-{suffix}"),
                GovernedTaskMutation::SubmitClaim {
                    claim: WorkerCompletionClaimInput {
                        actor: actor(GovernedActorKind::Worker, "worker-1"),
                        summary: "implementation complete".into(),
                        subject_revision: oid.clone(),
                        artifact_ids: vec!["artifact-1".into()],
                        diff_ref: Some(format!("git:{oid}")),
                    },
                },
            ))
            .unwrap();
        let verified = verify(
            state,
            &claimed,
            &format!("verify-{suffix}"),
            GovernedVerificationOutcome::Passed,
        );
        recommend_accept(state, &verified, &format!("review-{suffix}"))
    }

    #[test]
    fn profiled_evidence_plus_an_authenticated_operator_yields_the_authenticated_assurance() {
        use impulse_ops::memory_candidate::AcceptedRunSourceAssurance;

        let (_root, state) = state();
        let judged = profiled_awaiting_operator(&state, "profiled-auth");
        operator_decide_authenticated(
            &state,
            &judged,
            "approve-profiled-auth",
            OperatorAuthentication::CapabilityAuthenticated,
        );

        let candidates = state
            .list_accepted_run_memory_candidates("impulse-test")
            .unwrap();
        assert_eq!(
            candidates.len(),
            1,
            "exactly one candidate per accepted run"
        );
        assert_eq!(
            candidates[0].source_assurance,
            AcceptedRunSourceAssurance::DaemonProfiledEvidenceAuthenticatedOperator
        );
        assert!(candidates[0]
            .proposed_summary
            .contains("authenticated operator"));
        candidates[0].validate_shape().unwrap();
    }

    #[test]
    fn profiled_evidence_with_a_declared_operator_keeps_the_declared_assurance() {
        use impulse_ops::memory_candidate::AcceptedRunSourceAssurance;

        let (_root, state) = state();
        let judged = profiled_awaiting_operator(&state, "profiled-declared");
        operator_decide(
            &state,
            &judged,
            "approve-profiled-declared",
            OperatorDecisionKind::Approve,
        );

        let candidates = state
            .list_accepted_run_memory_candidates("impulse-test")
            .unwrap();
        assert_eq!(
            candidates[0].source_assurance,
            AcceptedRunSourceAssurance::DaemonProfiledEvidenceDeclaredOperator
        );
        assert!(!candidates[0].source_assurance.is_authenticated_operator());
    }

    #[test]
    fn a_ledger_at_a_superseded_derivation_version_reconciles_instead_of_failing_startup() {
        let (_root, state) = state();
        let accepted = accept_run(&state, "supersede");
        let before = state
            .list_accepted_run_memory_candidates("impulse-test")
            .unwrap();
        assert_eq!(before.len(), 1);

        // Simulate a ledger written before the ADR-0018 derivation bump: the
        // stored candidate carries the previous derivation version (and, with
        // it, a different id than today's derivation produces).
        rewrite_persisted_candidate_ledger(&state, |ledger| {
            let candidates = ledger["candidates"].as_object_mut().unwrap();
            let (id, mut candidate) = candidates
                .iter()
                .next()
                .map(|(k, v)| (k.clone(), v.clone()))
                .unwrap();
            candidates.remove(&id);
            candidate["derivation_version"] = serde_json::json!(
                impulse_ops::memory_candidate::ACCEPTED_RUN_MEMORY_DERIVATION_VERSION - 1
            );
            let legacy_id = format!("memory-candidate-{}", "f".repeat(64));
            candidate["id"] = serde_json::json!(legacy_id);
            candidates.insert(legacy_id, candidate);
        });

        let reloaded = State::new(state.storage().base_path().to_path_buf()).unwrap();
        let after = reloaded
            .list_accepted_run_memory_candidates("impulse-test")
            .unwrap();
        assert_eq!(
            after, before,
            "the superseded entry is dropped and re-derived from governed-task truth"
        );
        assert_eq!(
            reloaded
                .get_governed_task("impulse-test", &accepted.id)
                .unwrap()
                .unwrap(),
            accepted,
            "governed-task truth is untouched by the projection repair"
        );
    }

    // ---------------------------------------------------------------------
    // ADR-0019: staged Builder world scope
    // ---------------------------------------------------------------------

    fn staged_oid(character: char) -> String {
        character.to_string().repeat(40)
    }

    fn staged_registration(state: &State, request_id: &str) -> GovernedTaskRegistration {
        staged_registration_at(state, request_id, &staged_oid('a'))
    }

    fn staged_registration_at(
        state: &State,
        request_id: &str,
        initial_subject_revision: &str,
    ) -> GovernedTaskRegistration {
        let root = state.storage().base_path().parent().unwrap();
        let assignment = impulse_ops::role_assignment::canonical_governed_builder_assignment();
        let compatibility = impulse_ops::agent_registry::AgentRegistry::builtin()
            .evaluate_role_compatibility(
                &impulse_ops::agent_registry::AgentPlatformId::try_new("ion").unwrap(),
                &assignment,
            )
            .unwrap();
        GovernedTaskRegistration::builder(
            request_id,
            format!("task-{request_id}"),
            "impulse-test",
            root.display().to_string(),
            "Ship the staged scope",
            "worker-1",
            "ion",
        )
        .world_scope(WorldScope::StagedAuthoritative)
        .verification_profile(
            impulse_ops::governed_task::GovernedVerificationProfile::RustWorkspaceV1,
        )
        .acceptance_criteria(vec!["the gate is green".to_string()])
        .initial_subject_revision(initial_subject_revision.to_string())
        .role_assignment(assignment)
        .role_compatibility(compatibility)
        .build()
        .unwrap()
    }

    fn staged_root_for(task: &GovernedTaskRun) -> String {
        task.expected_staged_worktree_root()
            .unwrap()
            .display()
            .to_string()
    }

    fn materialize(state: &State, task: &GovernedTaskRun, request_id: &str) -> GovernedTaskRun {
        state
            .mutate_governed_task(mutation(
                task,
                request_id,
                GovernedTaskMutation::MaterializeStagedWorktree {
                    staged: StagedWorktreeInput {
                        actor: actor(GovernedActorKind::System, "impulse-daemon"),
                        root: staged_root_for(task),
                        initial_subject_revision: staged_oid('a'),
                        shared_config_digest: test_shared_config_digest(),
                    },
                },
            ))
            .unwrap()
    }

    fn staged_claim(
        state: &State,
        task: &GovernedTaskRun,
        request_id: &str,
        subject: &str,
    ) -> GovernedTaskRun {
        state
            .mutate_governed_task(mutation(
                task,
                request_id,
                GovernedTaskMutation::SubmitClaim {
                    claim: WorkerCompletionClaimInput {
                        actor: actor(GovernedActorKind::Worker, "worker-1"),
                        summary: "implementation complete".into(),
                        subject_revision: subject.to_string(),
                        artifact_ids: vec![],
                        diff_ref: None,
                    },
                },
            ))
            .unwrap()
    }

    fn launch(state: &State, task: &GovernedTaskRun, request_id: &str) -> GovernedTaskRun {
        state
            .mutate_governed_task(mutation(
                task,
                request_id,
                GovernedTaskMutation::MarkRunning {
                    actor: actor(GovernedActorKind::System, "impulse-daemon"),
                },
            ))
            .unwrap()
    }

    /// Drive one staged task all the way to `accepted` on the given subject OID.
    fn staged_accepted(state: &State, request_id: &str, subject: &str) -> GovernedTaskRun {
        let task = state
            .register_governed_task(staged_registration(state, request_id))
            .unwrap();
        let task = materialize(state, &task, &format!("{request_id}-staged"));
        let task = launch(state, &task, &format!("{request_id}-run"));
        let task = staged_claim(state, &task, &format!("{request_id}-claim"), subject);
        let task = verify(
            state,
            &task,
            &format!("{request_id}-verify"),
            GovernedVerificationOutcome::Passed,
        );
        let task = recommend_accept(state, &task, &format!("{request_id}-supervisor"));
        operator_decide(
            state,
            &task,
            &format!("{request_id}-operator"),
            OperatorDecisionKind::Approve,
        )
    }

    fn promotion_request(
        task: &GovernedTaskRun,
        request_id: &str,
        outcome: GovernedPromotionOutcome,
    ) -> GovernedTaskMutationRequest {
        mutation(
            task,
            request_id,
            GovernedTaskMutation::RecordPromotion {
                promotion: GovernedPromotionInput {
                    actor: actor(GovernedActorKind::System, "impulse-daemon"),
                    accepted_revision: task.latest_claim().unwrap().subject_revision.clone(),
                    initial_subject_revision: staged_oid('a'),
                    outcome,
                },
            },
        )
    }

    #[test]
    fn test_materialize_staged_worktree_records_the_derived_root_and_event() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "staged-1"))
            .unwrap();
        assert_eq!(task.world_scope, WorldScope::StagedAuthoritative);
        assert!(task.staged_worktree.is_none());
        // A staged task has no launch directory until materialization.
        assert!(task.launch_working_directory().is_err());

        let task = materialize(&state, &task, "staged-1-worktree");

        let staged = task.staged_worktree.as_ref().expect("staged worktree");
        assert_eq!(staged.status, StagedWorktreeStatus::Active);
        assert_eq!(staged.root, staged_root_for(&task));
        assert_eq!(staged.initial_subject_revision, staged_oid('a'));
        assert_eq!(task.launch_working_directory().unwrap(), staged.root);
        assert_eq!(
            task.events.last().unwrap().kind,
            GovernedTaskEventKind::StagedWorktreeMaterialized
        );
    }

    #[test]
    fn test_materialize_rejects_an_authoritative_task() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(registration(&state, "plain-1"))
            .unwrap();
        let error = state
            .mutate_governed_task(mutation(
                &task,
                "plain-1-worktree",
                GovernedTaskMutation::MaterializeStagedWorktree {
                    staged: StagedWorktreeInput {
                        actor: actor(GovernedActorKind::System, "impulse-daemon"),
                        root: staged_root_for(&task),
                        initial_subject_revision: staged_oid('a'),
                        shared_config_digest: test_shared_config_digest(),
                    },
                },
            ))
            .expect_err("only a staged scope materializes a worktree");
        assert!(error.to_string().contains("staged_authoritative"));
    }

    #[test]
    fn test_materialize_rejects_a_root_outside_the_derived_path() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "staged-2"))
            .unwrap();
        let error = state
            .mutate_governed_task(mutation(
                &task,
                "staged-2-worktree",
                GovernedTaskMutation::MaterializeStagedWorktree {
                    staged: StagedWorktreeInput {
                        actor: actor(GovernedActorKind::System, "impulse-daemon"),
                        root: "/tmp/somewhere-else".to_string(),
                        initial_subject_revision: staged_oid('a'),
                        shared_config_digest: test_shared_config_digest(),
                    },
                },
            ))
            .expect_err("a staged worktree root is daemon-derived, never caller-chosen");
        assert!(error.to_string().contains("daemon-derived path"));
    }

    #[test]
    fn test_materialize_rejects_a_revision_other_than_the_registered_initial_oid() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "staged-3"))
            .unwrap();
        let error = state
            .mutate_governed_task(mutation(
                &task,
                "staged-3-worktree",
                GovernedTaskMutation::MaterializeStagedWorktree {
                    staged: StagedWorktreeInput {
                        actor: actor(GovernedActorKind::System, "impulse-daemon"),
                        root: staged_root_for(&task),
                        initial_subject_revision: staged_oid('b'),
                        shared_config_digest: test_shared_config_digest(),
                    },
                },
            ))
            .expect_err("a staged worktree must start at the attested OID");
        assert!(error.to_string().contains("registered initial Git OID"));
    }

    #[test]
    fn test_materialize_rejects_a_second_worktree() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "staged-4"))
            .unwrap();
        let task = materialize(&state, &task, "staged-4-worktree");
        let error = state
            .mutate_governed_task(mutation(
                &task,
                "staged-4-again",
                GovernedTaskMutation::MaterializeStagedWorktree {
                    staged: StagedWorktreeInput {
                        actor: actor(GovernedActorKind::System, "impulse-daemon"),
                        root: staged_root_for(&task),
                        initial_subject_revision: staged_oid('a'),
                        shared_config_digest: test_shared_config_digest(),
                    },
                },
            ))
            .expect_err("a staged worktree is materialized exactly once");
        assert!(error.to_string().contains("already materialized"));
    }

    #[test]
    fn test_materialize_rejects_a_task_that_left_the_registered_state() {
        let (_root, state) = state();
        let launched = state
            .register_governed_task(staged_registration(&state, "staged-5"))
            .unwrap();
        // A staged task can no longer reach `running` without a worktree (see
        // `test_mark_running_requires_a_materialized_staged_worktree`), so the
        // reachable way to leave `registered` without one is a failed launch.
        let launched = state
            .mutate_governed_task(mutation(
                &launched,
                "staged-5-launch-failed",
                GovernedTaskMutation::MarkLaunchFailed {
                    actor: actor(GovernedActorKind::System, "impulse-daemon"),
                    reason: "runtime never started".into(),
                },
            ))
            .unwrap();
        assert_eq!(
            launched.execution_state,
            GovernedExecutionState::LaunchFailed
        );
        let error = state
            .mutate_governed_task(mutation(
                &launched,
                "staged-5-worktree",
                GovernedTaskMutation::MaterializeStagedWorktree {
                    staged: StagedWorktreeInput {
                        actor: actor(GovernedActorKind::System, "impulse-daemon"),
                        root: staged_root_for(&launched),
                        initial_subject_revision: staged_oid('a'),
                        shared_config_digest: test_shared_config_digest(),
                    },
                },
            ))
            .expect_err("a staged worktree exists before the runtime launches");
        assert!(error.to_string().contains("before the runtime launches"));
    }

    #[test]
    fn test_discard_requires_rejection_or_a_completed_promotion() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "staged-6"))
            .unwrap();
        let task = materialize(&state, &task, "staged-6-worktree");
        let error = state
            .mutate_governed_task(mutation(
                &task,
                "staged-6-discard",
                GovernedTaskMutation::DiscardStagedWorktree {
                    actor: actor(GovernedActorKind::System, "impulse-daemon"),
                    reason: "cleaning up early".into(),
                },
            ))
            .expect_err("a live staged worktree is not discardable");
        assert!(error
            .to_string()
            .contains("after rejection or a completed promotion"));
    }

    /// ADR-0019: a cancel records runtime exit and leaves review awaiting a
    /// claim. The ledger must accept the discard. The same execution state
    /// after acceptance, with no promotion, must still refuse.
    #[test]
    fn test_runtime_exited_while_awaiting_claim_can_discard_the_staged_worktree() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "cancel-discard"))
            .unwrap();
        let task = materialize(&state, &task, "cancel-discard-worktree");
        let task = launch(&state, &task, "cancel-discard-run");
        let exited = state
            .mutate_governed_task(mutation(
                &task,
                "cancel-discard-exit",
                GovernedTaskMutation::MarkRuntimeExited {
                    actor: actor(GovernedActorKind::System, "impulse-daemon"),
                    reason: Some("operator cancelled the run".into()),
                    exit_kind: Default::default(),
                },
            ))
            .unwrap();
        assert_eq!(
            exited.execution_state,
            GovernedExecutionState::RuntimeExited
        );
        assert_eq!(exited.review_state, GovernedReviewState::AwaitingClaim);
        assert!(staged_worktree_is_discardable(&exited));

        let mut accepted = exited.clone();
        accepted.review_state = GovernedReviewState::Accepted;
        assert!(
            !staged_worktree_is_discardable(&accepted),
            "an accepted exit with no promotion still owns its checkout"
        );

        let discarded = state
            .mutate_governed_task(mutation(
                &exited,
                "cancel-discard-discard",
                GovernedTaskMutation::DiscardStagedWorktree {
                    actor: actor(GovernedActorKind::System, "impulse-daemon"),
                    reason: "mid-run cancel left an unused checkout".into(),
                },
            ))
            .expect("a cancelled run's staged worktree must be discardable");
        assert_eq!(
            discarded
                .staged_worktree
                .as_ref()
                .map(|staged| staged.status),
            Some(StagedWorktreeStatus::Discarded)
        );
    }

    /// After a mid-run cancel the checkout can be discarded while review is
    /// still `AwaitingClaim`. A later claim has no tree to name and must be
    /// refused. Review stays awaiting a claim; this gate does not move it.
    #[test]
    fn test_submit_claim_refuses_after_discarded_staged_worktree() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "claim-after-discard"))
            .unwrap();
        let task = materialize(&state, &task, "claim-after-discard-worktree");
        let task = launch(&state, &task, "claim-after-discard-run");
        let exited = state
            .mutate_governed_task(mutation(
                &task,
                "claim-after-discard-exit",
                GovernedTaskMutation::MarkRuntimeExited {
                    actor: actor(GovernedActorKind::System, "impulse-daemon"),
                    reason: Some("operator cancelled the run".into()),
                    exit_kind: Default::default(),
                },
            ))
            .unwrap();
        assert_eq!(
            exited.execution_state,
            GovernedExecutionState::RuntimeExited
        );
        assert_eq!(exited.review_state, GovernedReviewState::AwaitingClaim);

        let discarded = state
            .mutate_governed_task(mutation(
                &exited,
                "claim-after-discard-discard",
                GovernedTaskMutation::DiscardStagedWorktree {
                    actor: actor(GovernedActorKind::System, "impulse-daemon"),
                    reason: "mid-run cancel left an unused checkout".into(),
                },
            ))
            .unwrap();
        assert!(discarded.active_staged_worktree().is_none());
        assert_eq!(
            discarded
                .staged_worktree
                .as_ref()
                .map(|staged| staged.status),
            Some(StagedWorktreeStatus::Discarded)
        );
        assert_eq!(discarded.review_state, GovernedReviewState::AwaitingClaim);

        let error = state
            .mutate_governed_task(mutation(
                &discarded,
                "claim-after-discard-claim",
                GovernedTaskMutation::SubmitClaim {
                    claim: WorkerCompletionClaimInput {
                        actor: actor(GovernedActorKind::Worker, "worker-1"),
                        summary: "implementation complete".into(),
                        subject_revision: staged_oid('b'),
                        artifact_ids: vec![],
                        diff_ref: None,
                    },
                },
            ))
            .expect_err("a discarded staged checkout cannot accept a worker claim");
        assert!(error.to_string().contains("active staged worktree"));

        let stored = state
            .get_governed_task("impulse-test", &discarded.id)
            .unwrap()
            .expect("the discarded task remains on the ledger");
        assert!(stored.claims.is_empty());
        assert_eq!(stored.review_state, GovernedReviewState::AwaitingClaim);
        assert_eq!(
            stored.execution_state,
            GovernedExecutionState::RuntimeExited
        );
        assert_eq!(stored.revision, discarded.revision);
    }

    fn operator_cancel(reason: &str) -> GovernedTaskMutation {
        GovernedTaskMutation::MarkRuntimeExited {
            actor: actor(GovernedActorKind::System, "impulse-daemon"),
            reason: Some(reason.to_string()),
            exit_kind: GovernedExitKind::OperatorCancelled,
        }
    }

    fn worker_claim(summary: &str, subject: &str) -> GovernedTaskMutation {
        GovernedTaskMutation::SubmitClaim {
            claim: WorkerCompletionClaimInput {
                actor: actor(GovernedActorKind::Worker, "worker-1"),
                summary: summary.to_string(),
                subject_revision: subject.to_string(),
                artifact_ids: vec![],
                diff_ref: None,
            },
        }
    }

    /// An answered cancel refuses a later claim on an authoritative task, and
    /// keeps the claim that was recorded while the run was still going.
    #[test]
    fn test_submit_claim_refuses_after_operator_cancel_authoritative_scope() {
        let (root, state) = state();
        let task = state
            .register_governed_task(registration(&state, "cancel-auth"))
            .unwrap();
        let running = launch(&state, &task, "cancel-auth-run");
        let claimed = claim(&state, &running, "cancel-auth-claim");
        let failed = verify(
            &state,
            &claimed,
            "cancel-auth-verify",
            GovernedVerificationOutcome::Failed,
        );
        assert_eq!(failed.review_state, GovernedReviewState::VerificationFailed);
        let prior_summary = failed.latest_claim().unwrap().summary.clone();

        let cancelled = state
            .mutate_governed_task(mutation(
                &failed,
                "cancel-auth-exit",
                operator_cancel("operator cancelled the run"),
            ))
            .unwrap();
        assert_eq!(
            cancelled.execution_state,
            GovernedExecutionState::RuntimeExited
        );
        assert_eq!(cancelled.exit_kind, GovernedExitKind::OperatorCancelled);
        assert_eq!(cancelled.claims.len(), 1);
        assert_eq!(cancelled.latest_claim().unwrap().summary, prior_summary);

        let error = state
            .mutate_governed_task(mutation(
                &cancelled,
                "cancel-auth-late-claim",
                worker_claim("late claim after cancel", "abc123"),
            ))
            .expect_err("a claim after an answered cancel is refused");
        assert!(error
            .to_string()
            .contains("run was cancelled; claim refused"));

        let stored = state
            .get_governed_task("impulse-test", &cancelled.id)
            .unwrap()
            .expect("cancelled task remains on the ledger");
        assert_eq!(stored.claims.len(), 1);
        assert_eq!(stored.latest_claim().unwrap().summary, prior_summary);
        assert_eq!(stored.revision, cancelled.revision);
        assert_eq!(stored.exit_kind, GovernedExitKind::OperatorCancelled);
        assert_eq!(stored.review_state, GovernedReviewState::VerificationFailed);

        let base = root.path().join("impulse-test").join(".impulse");
        let reloaded = State::new(base).expect("an operator-cancelled ledger must reload");
        let reloaded_task = reloaded
            .get_governed_task("impulse-test", &cancelled.id)
            .unwrap()
            .expect("cancelled task survives reload");
        assert_eq!(reloaded_task.exit_kind, GovernedExitKind::OperatorCancelled);
        assert_eq!(reloaded_task.claims.len(), 1);
        assert_eq!(reloaded_task, stored);
    }

    /// The same refusal applies while the staged checkout is still active.
    /// Discard is not what blocks the claim.
    #[test]
    fn test_submit_claim_refuses_after_operator_cancel_before_discard_staged_scope() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "cancel-staged"))
            .unwrap();
        let task = materialize(&state, &task, "cancel-staged-worktree");
        let running = launch(&state, &task, "cancel-staged-run");
        let claimed = staged_claim(&state, &running, "cancel-staged-claim", &staged_oid('b'));
        let failed = verify(
            &state,
            &claimed,
            "cancel-staged-verify",
            GovernedVerificationOutcome::Failed,
        );
        assert!(failed.active_staged_worktree().is_some());
        let prior_summary = failed.latest_claim().unwrap().summary.clone();

        let cancelled = state
            .mutate_governed_task(mutation(
                &failed,
                "cancel-staged-exit",
                operator_cancel("operator cancelled the run"),
            ))
            .unwrap();
        assert_eq!(cancelled.exit_kind, GovernedExitKind::OperatorCancelled);
        assert!(cancelled.active_staged_worktree().is_some());
        assert_eq!(cancelled.claims.len(), 1);

        let error = state
            .mutate_governed_task(mutation(
                &cancelled,
                "cancel-staged-late-claim",
                worker_claim("late staged claim", &staged_oid('c')),
            ))
            .expect_err("a staged claim after cancel is refused before discard");
        let message = error.to_string();
        assert!(message.contains("run was cancelled; claim refused"));
        assert!(!message.contains("active staged worktree"));

        let stored = state
            .get_governed_task("impulse-test", &cancelled.id)
            .unwrap()
            .expect("cancelled staged task remains on the ledger");
        assert_eq!(stored.claims.len(), 1);
        assert_eq!(stored.latest_claim().unwrap().summary, prior_summary);
        assert!(stored.active_staged_worktree().is_some());
        assert_eq!(stored.revision, cancelled.revision);
    }

    /// A ledger written before `exit_kind` existed must reload as a natural
    /// exit, including a claim recorded after prose that merely says the
    /// operator cancelled. Replay does not re-judge that claim.
    #[test]
    fn test_replay_of_pre_exit_kind_ledger_reads_as_natural_exit() {
        let (root, state) = state();
        let registered = state
            .register_governed_task(registration(&state, "legacy-exit"))
            .unwrap();
        let running = launch(&state, &registered, "legacy-exit-run");
        let exited = state
            .mutate_governed_task(mutation(
                &running,
                "legacy-exit-exit",
                GovernedTaskMutation::MarkRuntimeExited {
                    actor: actor(GovernedActorKind::System, "impulse-daemon"),
                    reason: Some("operator cancelled the run".into()),
                    exit_kind: GovernedExitKind::Natural,
                },
            ))
            .unwrap();
        let claimed = claim(&state, &exited, "legacy-exit-claim");
        assert_eq!(claimed.exit_kind, GovernedExitKind::Natural);
        assert_eq!(claimed.claims.len(), 1);
        let summary = claimed.latest_claim().unwrap().summary.clone();

        rewrite_persisted_ledger(&state, |ledger| {
            let tasks = ledger["tasks"].as_object_mut().expect("tasks object");
            for task in tasks.values_mut() {
                task.as_object_mut()
                    .expect("task object")
                    .remove("exit_kind");
            }
        });

        let base = root.path().join("impulse-test").join(".impulse");
        let reloaded = State::new(base).expect("a pre-exit_kind ledger must still load");
        let stored = reloaded
            .get_governed_task("impulse-test", &claimed.id)
            .unwrap()
            .expect("legacy task survives reload");
        assert_eq!(stored.exit_kind, GovernedExitKind::Natural);
        assert_eq!(
            stored.execution_state,
            GovernedExecutionState::RuntimeExited
        );
        assert_eq!(stored.claims.len(), 1);
        assert_eq!(stored.latest_claim().unwrap().summary, summary);
        assert_eq!(stored.revision, claimed.revision);
    }

    /// A second cancel of an already-exited run succeeds and writes nothing.
    /// A later natural exit does not overwrite the answered cancel.
    #[test]
    fn test_second_cancel_on_exited_task_is_noop() {
        let (_root, state) = state();
        let registered = state
            .register_governed_task(registration(&state, "second-cancel"))
            .unwrap();
        let running = launch(&state, &registered, "second-cancel-run");
        let cancelled = state
            .mutate_governed_task(mutation(
                &running,
                "second-cancel-exit",
                operator_cancel("operator cancelled the run"),
            ))
            .unwrap();
        assert_eq!(cancelled.exit_kind, GovernedExitKind::OperatorCancelled);

        let again = state
            .mutate_governed_task(mutation(
                &cancelled,
                "second-cancel-again",
                operator_cancel("operator cancelled the run again"),
            ))
            .expect("cancelling an already-exited task succeeds");
        assert_eq!(again, cancelled);
        assert_eq!(again.revision, cancelled.revision);
        assert_eq!(again.events.len(), cancelled.events.len());
        assert_eq!(again.exit_kind, GovernedExitKind::OperatorCancelled);

        let overwrite = state
            .mutate_governed_task(mutation(
                &again,
                "second-cancel-natural",
                GovernedTaskMutation::MarkRuntimeExited {
                    actor: actor(GovernedActorKind::System, "impulse-daemon"),
                    reason: Some("runtime exited".into()),
                    exit_kind: GovernedExitKind::Natural,
                },
            ))
            .expect_err("a later natural exit must not overwrite an answered cancel");
        assert!(overwrite
            .to_string()
            .contains("runtime exit requires a running task"));
        let stored = state
            .get_governed_task("impulse-test", &cancelled.id)
            .unwrap()
            .expect("cancelled task remains");
        assert_eq!(stored, cancelled);

        let natural_registered = state
            .register_governed_task(registration(&state, "natural-then-cancel"))
            .unwrap();
        let natural_running = launch(&state, &natural_registered, "natural-then-cancel-run");
        let natural = state
            .mutate_governed_task(mutation(
                &natural_running,
                "natural-then-cancel-exit",
                GovernedTaskMutation::MarkRuntimeExited {
                    actor: actor(GovernedActorKind::System, "impulse-daemon"),
                    reason: Some("runtime exited".into()),
                    exit_kind: GovernedExitKind::Natural,
                },
            ))
            .unwrap();
        let late_cancel = state
            .mutate_governed_task(mutation(
                &natural,
                "natural-then-cancel-cancel",
                operator_cancel("operator cancelled the run"),
            ))
            .expect("cancelling an already-terminal run succeeds");
        assert_eq!(late_cancel, natural);
        assert_eq!(late_cancel.exit_kind, GovernedExitKind::Natural);
    }

    #[test]
    fn test_rejection_discards_the_staged_worktree() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "staged-7"))
            .unwrap();
        let task = materialize(&state, &task, "staged-7-worktree");
        let task = launch(&state, &task, "staged-7-run");
        let task = staged_claim(&state, &task, "staged-7-claim", &staged_oid('b'));
        let task = verify(
            &state,
            &task,
            "staged-7-verify",
            GovernedVerificationOutcome::Passed,
        );
        let task = recommend_accept(&state, &task, "staged-7-supervisor");
        let task = operator_decide(
            &state,
            &task,
            "staged-7-operator",
            OperatorDecisionKind::Reject,
        );
        assert_eq!(task.review_state, GovernedReviewState::Rejected);

        let task = state
            .mutate_governed_task(mutation(
                &task,
                "staged-7-discard",
                GovernedTaskMutation::DiscardStagedWorktree {
                    actor: actor(GovernedActorKind::System, "impulse-daemon"),
                    reason: "rejected outcome".into(),
                },
            ))
            .unwrap();
        assert_eq!(
            task.staged_worktree.as_ref().unwrap().status,
            StagedWorktreeStatus::Discarded
        );
        assert!(task.active_staged_worktree().is_none());
        // Discarded: the staged task has no launch directory again, and must
        // not silently fall back to the canonical workspace.
        assert!(task.launch_working_directory().is_err());
        assert_eq!(
            task.events.last().unwrap().kind,
            GovernedTaskEventKind::StagedWorktreeDiscarded
        );

        let error = state
            .mutate_governed_task(mutation(
                &task,
                "staged-7-discard-again",
                GovernedTaskMutation::DiscardStagedWorktree {
                    actor: actor(GovernedActorKind::System, "impulse-daemon"),
                    reason: "again".into(),
                },
            ))
            .expect_err("a discarded worktree cannot be discarded twice");
        assert!(error.to_string().contains("already discarded"));
    }

    #[test]
    fn test_promotion_requires_an_accepted_task() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "staged-8"))
            .unwrap();
        let task = materialize(&state, &task, "staged-8-worktree");
        let task = launch(&state, &task, "staged-8-run");
        let task = staged_claim(&state, &task, "staged-8-claim", &staged_oid('b'));
        let error = state
            .mutate_governed_task(promotion_request(
                &task,
                "staged-8-promote",
                GovernedPromotionOutcome::Promoted {
                    promoted_revision: staged_oid('b'),
                },
            ))
            .expect_err("promotion requires operator acceptance");
        assert!(error.to_string().contains("accepted governed task"));
    }

    #[test]
    fn test_promotion_records_a_promoted_outcome_and_leaves_review_state_accepted() {
        let (_root, state) = state();
        let task = staged_accepted(&state, "staged-9", &staged_oid('b'));
        let task = state
            .mutate_governed_task(promotion_request(
                &task,
                "staged-9-promote",
                GovernedPromotionOutcome::Promoted {
                    promoted_revision: staged_oid('b'),
                },
            ))
            .unwrap();

        assert_eq!(task.review_state, GovernedReviewState::Accepted);
        assert_eq!(task.promotions.len(), 1);
        assert!(task.latest_promotion().unwrap().outcome.is_promoted());
        assert_eq!(
            task.events.last().unwrap().kind,
            GovernedTaskEventKind::PromotionRecorded
        );

        let error = state
            .mutate_governed_task(promotion_request(
                &task,
                "staged-9-promote-again",
                GovernedPromotionOutcome::Promoted {
                    promoted_revision: staged_oid('b'),
                },
            ))
            .expect_err("an outcome is promoted exactly once");
        assert!(error.to_string().contains("already promoted"));
    }

    #[test]
    fn test_blocked_promotion_is_an_execution_fact_that_allows_a_retry() {
        let (_root, state) = state();
        let task = staged_accepted(&state, "staged-10", &staged_oid('b'));
        let task = state
            .mutate_governed_task(promotion_request(
                &task,
                "staged-10-blocked",
                GovernedPromotionOutcome::PromotionBlocked {
                    canonical_head: staged_oid('c'),
                    reason: PromotionBlockedReason::CanonicalHeadMoved,
                },
            ))
            .unwrap();
        assert_eq!(task.review_state, GovernedReviewState::Accepted);
        assert!(!task.latest_promotion().unwrap().outcome.is_promoted());
        assert!(task.active_staged_worktree().is_some());

        let task = state
            .mutate_governed_task(promotion_request(
                &task,
                "staged-10-retry",
                GovernedPromotionOutcome::Promoted {
                    promoted_revision: staged_oid('b'),
                },
            ))
            .unwrap();
        assert_eq!(task.promotions.len(), 2);
        assert!(task.latest_promotion().unwrap().outcome.is_promoted());
    }

    #[test]
    fn test_promotion_rejects_incoherent_outcomes() {
        let (_root, state) = state();
        let task = staged_accepted(&state, "staged-11", &staged_oid('b'));

        let error = state
            .mutate_governed_task(promotion_request(
                &task,
                "staged-11-wrong-commit",
                GovernedPromotionOutcome::Promoted {
                    promoted_revision: staged_oid('d'),
                },
            ))
            .expect_err("a promotion must land exactly the accepted revision");
        assert!(error.to_string().contains("exactly the accepted"));

        let error = state
            .mutate_governed_task(promotion_request(
                &task,
                "staged-11-unmoved-head",
                GovernedPromotionOutcome::PromotionBlocked {
                    canonical_head: staged_oid('a'),
                    reason: PromotionBlockedReason::CanonicalHeadMoved,
                },
            ))
            .expect_err("an unmoved canonical head cannot block a promotion");
        assert!(error
            .to_string()
            .contains("blocked on a moved head only when that head differs"));

        let error = state
            .mutate_governed_task(mutation(
                &task,
                "staged-11-wrong-claim",
                GovernedTaskMutation::RecordPromotion {
                    promotion: GovernedPromotionInput {
                        actor: actor(GovernedActorKind::System, "impulse-daemon"),
                        accepted_revision: staged_oid('e'),
                        initial_subject_revision: staged_oid('a'),
                        outcome: GovernedPromotionOutcome::Promoted {
                            promoted_revision: staged_oid('e'),
                        },
                    },
                },
            ))
            .expect_err("a promotion must reference the accepted claim");
        assert!(error.to_string().contains("accepted claim's subject"));
    }

    #[test]
    fn test_promotion_then_discard_completes_the_staged_lifecycle_and_reloads() {
        let (root, state) = state();
        let task = staged_accepted(&state, "staged-12", &staged_oid('b'));
        let task = state
            .mutate_governed_task(promotion_request(
                &task,
                "staged-12-promote",
                GovernedPromotionOutcome::Promoted {
                    promoted_revision: staged_oid('b'),
                },
            ))
            .unwrap();
        let task = state
            .mutate_governed_task(mutation(
                &task,
                "staged-12-discard",
                GovernedTaskMutation::DiscardStagedWorktree {
                    actor: actor(GovernedActorKind::System, "impulse-daemon"),
                    reason: "promoted outcome".into(),
                },
            ))
            .unwrap();

        let base = root.path().join("impulse-test").join(".impulse");
        let reloaded = State::new(base).unwrap();
        let stored = reloaded
            .get_governed_task("impulse-test", &task.id)
            .unwrap()
            .expect("staged task survives reload");
        assert_eq!(stored, task);
    }

    #[test]
    fn test_staged_claims_carry_a_deterministic_loop_report_digest() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "staged-13"))
            .unwrap();
        let task = materialize(&state, &task, "staged-13-worktree");
        let task = launch(&state, &task, "staged-13-run");
        let task = staged_claim(&state, &task, "staged-13-claim", &staged_oid('b'));

        let digest = task
            .latest_claim()
            .unwrap()
            .loop_report_digest
            .as_deref()
            .expect("a staged claim carries loop evidence");
        assert!(digest.starts_with("sha256:"));
        assert_eq!(digest.len(), "sha256:".len() + 64);
        assert_eq!(task.review_state, GovernedReviewState::AwaitingVerification);
        assert_eq!(
            task.events.last().unwrap().kind,
            GovernedTaskEventKind::ClaimSubmitted
        );
    }

    #[test]
    fn test_authoritative_claims_carry_no_loop_evidence() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(registration(&state, "plain-2"))
            .unwrap();
        let task = launch(&state, &task, "plain-2-run");
        let task = claim(&state, &task, "plain-2-claim");
        assert!(task.latest_claim().unwrap().loop_report_digest.is_none());
    }

    /// Drive the staged task to the claim-cycle cap and prove the next claim
    /// trips the contract instead of advancing review.
    #[test]
    fn test_governed_builder_loop_trips_at_the_claim_cycle_cap() {
        let (root, state) = state();
        let mut task = state
            .register_governed_task(staged_registration(&state, "staged-14"))
            .unwrap();
        task = materialize(&state, &task, "staged-14-worktree");
        task = launch(&state, &task, "staged-14-run");

        for cycle in 0..crate::loop_contract::GOVERNED_BUILDER_MAX_CLAIM_CYCLES {
            task = staged_claim(
                &state,
                &task,
                &format!("staged-14-claim-{cycle}"),
                &staged_oid('b'),
            );
            assert_eq!(task.review_state, GovernedReviewState::AwaitingVerification);
            // A distinct failing command each cycle keeps the same-failure
            // detector from firing before the cycle cap does.
            task = state
                .mutate_governed_task(mutation(
                    &task,
                    &format!("staged-14-verify-{cycle}"),
                    GovernedTaskMutation::RecordVerification {
                        verification: GovernedVerificationInput {
                            actor: actor(GovernedActorKind::Verifier, "cargo-gate"),
                            claim_id: task.latest_claim().unwrap().id.clone(),
                            subject_revision: task.latest_claim().unwrap().subject_revision.clone(),
                            policy: "rust_workspace_v1".into(),
                            outcome: GovernedVerificationOutcome::Failed,
                            commands: vec![GovernedCommandEvidence {
                                name: format!("cargo step {cycle}"),
                                executable: "cargo".into(),
                                redacted_args: vec!["test".into()],
                                command_digest: digest('a'),
                                exit_code: Some(1),
                                success: false,
                                output_digest: digest('b'),
                                output_ref: None,
                                output_bytes: 4,
                                output_truncated: false,
                            }],
                            artifact_ids: vec![],
                            notes: None,
                        },
                    },
                ))
                .unwrap();
            assert_eq!(task.review_state, GovernedReviewState::VerificationFailed);
        }

        let tripped = staged_claim(&state, &task, "staged-14-claim-final", &staged_oid('b'));
        assert_eq!(tripped.review_state, GovernedReviewState::Escalated);
        assert_eq!(
            tripped.events.last().unwrap().kind,
            GovernedTaskEventKind::LoopTripped
        );
        assert!(tripped.events.last().unwrap().detail.contains("round cap"));
        assert!(tripped.latest_claim().unwrap().loop_report_digest.is_some());

        // Escalated is terminal for claims: the Builder cannot spend another cycle.
        let error = state
            .mutate_governed_task(mutation(
                &tripped,
                "staged-14-claim-after-trip",
                GovernedTaskMutation::SubmitClaim {
                    claim: WorkerCompletionClaimInput {
                        actor: actor(GovernedActorKind::Worker, "worker-1"),
                        summary: "one more".into(),
                        subject_revision: staged_oid('b'),
                        artifact_ids: vec![],
                        diff_ref: None,
                    },
                },
            ))
            .expect_err("an escalated task accepts no further claims");
        assert!(error.to_string().contains("does not accept a worker claim"));

        // The whole tripped history replays byte-for-byte on reload.
        let base = root.path().join("impulse-test").join(".impulse");
        let reloaded = State::new(base).unwrap();
        assert_eq!(
            reloaded
                .get_governed_task("impulse-test", &tripped.id)
                .unwrap()
                .expect("tripped task survives reload"),
            tripped
        );
    }

    #[test]
    fn test_governed_builder_loop_trips_on_a_repeated_verification_failure() {
        let (_root, state) = state();
        let mut task = state
            .register_governed_task(staged_registration(&state, "staged-15"))
            .unwrap();
        task = materialize(&state, &task, "staged-15-worktree");
        task = launch(&state, &task, "staged-15-run");

        for cycle in 0..crate::loop_contract::GOVERNED_BUILDER_SAME_FAILURE_STREAK {
            task = staged_claim(
                &state,
                &task,
                &format!("staged-15-claim-{cycle}"),
                &staged_oid('b'),
            );
            assert_eq!(task.review_state, GovernedReviewState::AwaitingVerification);
            task = verify(
                &state,
                &task,
                &format!("staged-15-verify-{cycle}"),
                GovernedVerificationOutcome::Failed,
            );
        }

        let tripped = staged_claim(&state, &task, "staged-15-claim-final", &staged_oid('b'));
        assert_eq!(tripped.review_state, GovernedReviewState::Escalated);
        assert!(tripped
            .events
            .last()
            .unwrap()
            .detail
            .contains("failed 3 times in a row"));
    }

    #[test]
    fn test_reloading_a_ledger_written_before_adr_0019_still_validates() {
        let (root, state) = state();
        let task = state
            .register_governed_task(registration(&state, "legacy-1"))
            .unwrap();
        let task = launch(&state, &task, "legacy-1-run");
        let task = claim(&state, &task, "legacy-1-claim");

        // Strip every field ADR-0019 introduced, exactly as a ledger written by
        // an older build would have persisted it.
        rewrite_persisted_ledger(&state, |ledger| {
            let tasks = ledger
                .get_mut("tasks")
                .and_then(serde_json::Value::as_object_mut)
                .expect("tasks object");
            for stored in tasks.values_mut() {
                let stored = stored.as_object_mut().expect("task object");
                stored.remove("world_scope");
                stored.remove("staged_worktree");
                stored.remove("promotions");
                for claim in stored
                    .get_mut("claims")
                    .and_then(serde_json::Value::as_array_mut)
                    .expect("claims array")
                {
                    claim
                        .as_object_mut()
                        .expect("claim object")
                        .remove("loop_report_digest");
                }
            }
        });

        let base = root.path().join("impulse-test").join(".impulse");
        let reloaded = State::new(base).unwrap();
        let stored = reloaded
            .get_governed_task("impulse-test", &task.id)
            .unwrap()
            .expect("a pre-ADR-0019 ledger still loads");
        assert_eq!(stored.world_scope, WorldScope::Authoritative);
        assert!(stored.staged_worktree.is_none());
        assert!(stored.promotions.is_empty());
        assert!(stored.latest_claim().unwrap().loop_report_digest.is_none());
    }

    #[test]
    fn test_a_tampered_loop_report_digest_fails_the_ledger_closed() {
        let (root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "staged-16"))
            .unwrap();
        let task = materialize(&state, &task, "staged-16-worktree");
        let task = launch(&state, &task, "staged-16-run");
        let _ = staged_claim(&state, &task, "staged-16-claim", &staged_oid('b'));

        rewrite_persisted_ledger(&state, |ledger| {
            let tasks = ledger
                .get_mut("tasks")
                .and_then(serde_json::Value::as_object_mut)
                .expect("tasks object");
            for stored in tasks.values_mut() {
                for claim in stored
                    .get_mut("claims")
                    .and_then(serde_json::Value::as_array_mut)
                    .expect("claims array")
                {
                    claim.as_object_mut().expect("claim object").insert(
                        "loop_report_digest".to_string(),
                        serde_json::Value::String(format!("sha256:{}", "0".repeat(64))),
                    );
                }
            }
        });

        let error = reload_error(
            root.path().join("impulse-test").join(".impulse"),
            "a rewritten loop report digest must fail the ledger closed",
        );
        assert!(format!("{error:#}").contains("stored loop report digest"));
    }

    #[test]
    fn test_a_tampered_staged_worktree_root_fails_the_ledger_closed() {
        let (root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "staged-17"))
            .unwrap();
        let _ = materialize(&state, &task, "staged-17-worktree");

        rewrite_persisted_ledger(&state, |ledger| {
            let tasks = ledger
                .get_mut("tasks")
                .and_then(serde_json::Value::as_object_mut)
                .expect("tasks object");
            for stored in tasks.values_mut() {
                stored
                    .get_mut("staged_worktree")
                    .and_then(serde_json::Value::as_object_mut)
                    .expect("staged worktree object")
                    .insert(
                        "root".to_string(),
                        serde_json::Value::String("/tmp/attacker".to_string()),
                    );
            }
        });

        let error = reload_error(
            root.path().join("impulse-test").join(".impulse"),
            "a rewritten staged worktree root must fail the ledger closed",
        );
        assert!(format!("{error:#}").contains("daemon-derived path"));
    }

    // ---------------------------------------------------------------------
    // Review round 1
    // ---------------------------------------------------------------------

    /// Drive a staged task to `Escalated` through the loop contract's own
    /// same-failure trip.
    fn staged_escalated(state: &State, request_id: &str) -> GovernedTaskRun {
        let mut task = state
            .register_governed_task(staged_registration(state, request_id))
            .unwrap();
        task = materialize(state, &task, &format!("{request_id}-staged"));
        task = launch(state, &task, &format!("{request_id}-run"));
        for cycle in 0..crate::loop_contract::GOVERNED_BUILDER_SAME_FAILURE_STREAK {
            task = staged_claim(
                state,
                &task,
                &format!("{request_id}-claim-{cycle}"),
                &staged_oid('b'),
            );
            task = verify(
                state,
                &task,
                &format!("{request_id}-verify-{cycle}"),
                GovernedVerificationOutcome::Failed,
            );
        }
        staged_claim(
            state,
            &task,
            &format!("{request_id}-claim-final"),
            &staged_oid('b'),
        )
    }

    fn discard(state: &State, task: &GovernedTaskRun, request_id: &str) -> Result<GovernedTaskRun> {
        state.mutate_governed_task(mutation(
            task,
            request_id,
            GovernedTaskMutation::DiscardStagedWorktree {
                actor: actor(GovernedActorKind::System, "impulse-daemon"),
                reason: "reclaiming the staged worktree".into(),
            },
        ))
    }

    /// P1-2: `Escalated` is terminal and accepts no further claims, so without
    /// this the loop-trip path leaks its worktree forever.
    #[test]
    fn test_escalated_task_can_discard_its_staged_worktree() {
        let (_root, state) = state();
        let task = staged_escalated(&state, "review-1");
        assert_eq!(task.review_state, GovernedReviewState::Escalated);

        let task = discard(&state, &task, "review-1-discard").expect("an escalated run reclaims");

        assert_eq!(
            task.staged_worktree.as_ref().unwrap().status,
            StagedWorktreeStatus::Discarded
        );
        assert!(task.active_staged_worktree().is_none());
    }

    /// P1-2: a runtime that never came up leaves a worktree nothing will use.
    #[test]
    fn test_launch_failed_task_can_discard_its_staged_worktree() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "review-2"))
            .unwrap();
        let task = materialize(&state, &task, "review-2-staged");
        let task = state
            .mutate_governed_task(mutation(
                &task,
                "review-2-failed",
                GovernedTaskMutation::MarkLaunchFailed {
                    actor: actor(GovernedActorKind::System, "impulse-daemon"),
                    reason: "runtime binary was not found".into(),
                },
            ))
            .unwrap();
        assert_eq!(task.execution_state, GovernedExecutionState::LaunchFailed);
        assert_eq!(task.review_state, GovernedReviewState::AwaitingClaim);

        let task = discard(&state, &task, "review-2-discard").expect("a failed launch reclaims");

        assert!(task.active_staged_worktree().is_none());
    }

    /// P1-2: after a blocked promotion the operator may reclaim the space
    /// instead of retrying.
    #[test]
    fn test_blocked_promotion_allows_discarding_the_staged_worktree() {
        let (_root, state) = state();
        let task = staged_accepted(&state, "review-3", &staged_oid('b'));
        let task = state
            .mutate_governed_task(promotion_request(
                &task,
                "review-3-blocked",
                GovernedPromotionOutcome::PromotionBlocked {
                    canonical_head: staged_oid('c'),
                    reason: PromotionBlockedReason::CanonicalHeadMoved,
                },
            ))
            .unwrap();

        let task = discard(&state, &task, "review-3-discard").expect("a blocked run reclaims");

        assert!(task.active_staged_worktree().is_none());
    }

    /// A live run still cannot have its worktree pulled out from under it.
    #[test]
    fn test_a_running_task_still_cannot_discard_its_staged_worktree() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "review-4"))
            .unwrap();
        let task = materialize(&state, &task, "review-4-staged");
        let task = launch(&state, &task, "review-4-run");

        let error = discard(&state, &task, "review-4-discard")
            .expect_err("a live Builder keeps its worktree");
        assert!(error.to_string().contains("after rejection"));
    }

    /// P1-3: revising the budget constants, or adding a `LoopReport` field,
    /// must never make an existing ledger unloadable.
    #[test]
    fn test_a_ledger_written_under_an_older_loop_version_still_loads() {
        let (root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "review-5"))
            .unwrap();
        let task = materialize(&state, &task, "review-5-staged");
        let task = launch(&state, &task, "review-5-run");
        let task = staged_claim(&state, &task, "review-5-claim", &staged_oid('b'));
        let stored_digest = task
            .latest_claim()
            .unwrap()
            .loop_report_digest
            .clone()
            .expect("a staged claim carries loop evidence");
        assert_eq!(
            task.latest_claim().unwrap().loop_report_version,
            Some(crate::loop_contract::GOVERNED_BUILDER_LOOP_VERSION)
        );

        // Pretend this build ships a later evidence version: every stored digest
        // was computed under constants this build no longer has.
        let base = root.path().join("impulse-test").join(".impulse");
        let reloaded = GOVERNED_LOOP_VERSION_OVERRIDE
            .with(|override_version| {
                override_version.set(Some(
                    crate::loop_contract::GOVERNED_BUILDER_LOOP_VERSION + 1,
                ));
                let reloaded = State::new(base);
                override_version.set(None);
                reloaded
            })
            .expect("a ledger written under an older loop version must still load");

        let stored = reloaded
            .get_governed_task("impulse-test", &task.id)
            .unwrap()
            .expect("the task survives the version bump");
        // Replayed verbatim: the digest and version are preserved, not recomputed.
        assert_eq!(
            stored.latest_claim().unwrap().loop_report_digest,
            Some(stored_digest)
        );
        assert_eq!(
            stored.latest_claim().unwrap().loop_report_version,
            Some(crate::loop_contract::GOVERNED_BUILDER_LOOP_VERSION)
        );
        assert_eq!(
            stored.review_state,
            GovernedReviewState::AwaitingVerification
        );
    }

    /// A loop trip written under an older version replays as a trip, even
    /// though this build's constants would not have tripped it.
    #[test]
    fn test_an_older_version_loop_trip_replays_as_a_trip() {
        let (root, state) = state();
        let tripped = staged_escalated(&state, "review-6");
        assert_eq!(tripped.review_state, GovernedReviewState::Escalated);

        let base = root.path().join("impulse-test").join(".impulse");
        let reloaded = GOVERNED_LOOP_VERSION_OVERRIDE
            .with(|override_version| {
                override_version.set(Some(
                    crate::loop_contract::GOVERNED_BUILDER_LOOP_VERSION + 1,
                ));
                let reloaded = State::new(base);
                override_version.set(None);
                reloaded
            })
            .expect("a tripped ledger written under an older loop version must still load");

        let stored = reloaded
            .get_governed_task("impulse-test", &tripped.id)
            .unwrap()
            .expect("the tripped task survives the version bump");
        assert_eq!(stored.review_state, GovernedReviewState::Escalated);
        assert_eq!(
            stored.events.last().unwrap().kind,
            GovernedTaskEventKind::LoopTripped
        );
    }

    /// Loop evidence must be structurally coherent whatever version wrote it.
    #[test]
    fn test_a_claim_with_a_digest_but_no_version_fails_the_ledger_closed() {
        let (root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "review-7"))
            .unwrap();
        let task = materialize(&state, &task, "review-7-staged");
        let task = launch(&state, &task, "review-7-run");
        let _ = staged_claim(&state, &task, "review-7-claim", &staged_oid('b'));

        rewrite_persisted_ledger(&state, |ledger| {
            let tasks = ledger
                .get_mut("tasks")
                .and_then(serde_json::Value::as_object_mut)
                .expect("tasks object");
            for stored in tasks.values_mut() {
                for claim in stored
                    .get_mut("claims")
                    .and_then(serde_json::Value::as_array_mut)
                    .expect("claims array")
                {
                    claim
                        .as_object_mut()
                        .expect("claim object")
                        .remove("loop_report_version");
                }
            }
        });

        let error = reload_error(
            root.path().join("impulse-test").join(".impulse"),
            "loop evidence without its version must fail the ledger closed",
        );
        assert!(format!("{error:#}").contains("missing digest or version"));
    }

    // ---------------------------------------------------------------------
    // Review round 3
    // ---------------------------------------------------------------------

    /// The ledger-wide failure this guards against: one round-2-shaped record
    /// with an active worktree and no pin key would otherwise fail
    /// `GovernedTaskLedger::load` and take every other task down with it.
    #[test]
    fn test_a_ledger_with_an_unpinned_staged_worktree_still_loads() {
        let (root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "round3-1"))
            .unwrap();
        let task = materialize(&state, &task, "round3-1-staged");

        // A genuine pre-pin ledger has no digest on the record *and* a receipt
        // fingerprint computed without one. Rewriting only the record would
        // fail on the fingerprint instead, and prove nothing about the pin.
        let staged = task.staged_worktree.as_ref().expect("staged worktree");
        let legacy_fingerprint = fingerprint_mutation(
            &task.project_id,
            &task.id,
            &GovernedTaskMutation::MaterializeStagedWorktree {
                staged: StagedWorktreeInput {
                    actor: staged.actor.clone(),
                    root: staged.root.clone(),
                    initial_subject_revision: staged.initial_subject_revision.clone(),
                    shared_config_digest: SharedRepositoryConfigPin::Unknown,
                },
            },
        )
        .unwrap();
        rewrite_persisted_ledger(&state, |ledger| {
            let tasks = ledger
                .get_mut("tasks")
                .and_then(serde_json::Value::as_object_mut)
                .expect("tasks object");
            for stored in tasks.values_mut() {
                stored
                    .get_mut("staged_worktree")
                    .and_then(serde_json::Value::as_object_mut)
                    .expect("staged worktree object")
                    .remove("shared_config_digest");
            }
            let receipts = ledger
                .get_mut("processed_requests")
                .and_then(serde_json::Value::as_object_mut)
                .expect("receipts object");
            for receipt in receipts.values_mut() {
                let receipt = receipt.as_object_mut().expect("receipt object");
                if receipt
                    .get("resulting_revision")
                    .and_then(serde_json::Value::as_u64)
                    == Some(1)
                {
                    receipt.insert(
                        "request_fingerprint".to_string(),
                        serde_json::Value::String(legacy_fingerprint.clone()),
                    );
                }
            }
        });

        let reloaded = State::new(root.path().join("impulse-test").join(".impulse"))
            .expect("a record written before the pin existed must not fail the ledger");
        let stored = reloaded
            .get_governed_task("impulse-test", &task.id)
            .unwrap()
            .expect("the unpinned task survives reload");
        let staged = stored.staged_worktree.as_ref().expect("staged worktree");
        assert!(staged.shared_config_digest.is_unknown());
        assert_eq!(staged.status, StagedWorktreeStatus::Active);
    }

    /// An unpinned worktree can never be promoted, so discard must always be
    /// available or the operator has no way out.
    #[test]
    fn test_an_unpinned_staged_worktree_is_always_discardable() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "round3-2"))
            .unwrap();
        let mut task = materialize(&state, &task, "round3-2-staged");
        // Simulate the reloaded shape: an active worktree with no pin, on a task
        // that is otherwise mid-run and would normally refuse a discard.
        if let Some(staged) = task.staged_worktree.as_mut() {
            staged.shared_config_digest = SharedRepositoryConfigPin::Unknown;
        }
        assert!(staged_worktree_is_discardable(&task));

        // A pinned worktree in the same state is still protected.
        let pinned = materialize(
            &state,
            &state
                .register_governed_task(staged_registration(&state, "round3-3"))
                .unwrap(),
            "round3-3-staged",
        );
        assert!(!staged_worktree_is_discardable(&pinned));
    }

    #[test]
    fn test_an_unpinned_staged_worktree_passes_record_validation() {
        require_shared_config_digest(&SharedRepositoryConfigPin::Unknown).unwrap();
        require_shared_config_digest(&test_shared_config_digest()).unwrap();
    }

    // -----------------------------------------------------------------------
    // Post-merge fixes for the #50 P1 review (2026-09-12)
    // -----------------------------------------------------------------------

    /// Fourth #50 P1 finding: `MarkRunning` checked only `execution_state`, so
    /// an operator could launch a `staged_authoritative` task with no staged
    /// worktree — and the contract then handed the launcher the canonical
    /// workspace, defeating the declared scope in silence.
    #[test]
    fn test_mark_running_requires_a_materialized_staged_worktree() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "p1-running-1"))
            .unwrap();
        assert!(task.staged_worktree.is_none());

        let error = state
            .mutate_governed_task(mutation(
                &task,
                "p1-running-1-run",
                GovernedTaskMutation::MarkRunning {
                    actor: actor(GovernedActorKind::System, "impulse-daemon"),
                },
            ))
            .expect_err("a staged task must not run before its worktree exists");
        assert!(
            error
                .to_string()
                .contains("staged worktree is materialized"),
            "{error}"
        );

        // The refusal is a no-op: no event, no state change.
        let stored = state
            .get_governed_task("impulse-test", &task.id)
            .unwrap()
            .expect("the task still exists");
        assert_eq!(stored.execution_state, GovernedExecutionState::Registered);
        assert_eq!(stored.revision, task.revision);

        // After materialization the same transition is allowed, and the launch
        // directory is the staged root rather than the canonical workspace.
        let materialized = materialize(&state, &task, "p1-running-1-staged");
        let running = launch(&state, &materialized, "p1-running-1-run-again");
        assert_eq!(running.execution_state, GovernedExecutionState::Running);
        assert_eq!(
            running.launch_working_directory().unwrap(),
            staged_root_for(&running)
        );
        assert_ne!(
            running.launch_working_directory().unwrap(),
            running.workspace_root
        );
    }

    /// Review round 3 on PR #53: `MarkRunning` also has to refuse a worktree
    /// whose pin this build cannot compare. Launching there burns a run — every
    /// producer refuses to run Git in it, so the Builder can never claim, verify,
    /// or promote — and the operator is left with a live agent and no path
    /// forward. Replay-exempt, like the materialization precondition.
    #[test]
    fn test_mark_running_requires_a_comparable_shared_config_pin() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "p1-pin-1"))
            .unwrap();
        let materialized = materialize(&state, &task, "p1-pin-1-staged");

        // A pin from a superseded scheme, exactly as an upgraded build reloads.
        let mut superseded = materialized.clone();
        if let Some(staged) = superseded.staged_worktree.as_mut() {
            let mut digest = staged
                .shared_config_digest
                .recorded()
                .expect("a freshly materialized worktree is pinned")
                .clone();
            digest.scheme_version =
                impulse_ops::governed_task::LEGACY_SHARED_REPOSITORY_CONFIG_SCHEME_VERSION;
            staged.shared_config_digest = SharedRepositoryConfigPin::Recorded(digest);
        }
        let error = apply_mutation(
            &mut superseded.clone(),
            GovernedTaskMutation::MarkRunning {
                actor: actor(GovernedActorKind::System, "impulse-daemon"),
            },
            superseded.revision + 1,
            MutationContext::live("2026-09-12T00:00:00Z", OperatorAuthentication::Declared),
        )
        .expect_err("an uncomparable pin is a dead end, not a slow start");
        assert!(error.to_string().contains("re-materialize"), "{error}");

        // The comparable pin the producer actually recorded is allowed.
        let running = launch(&state, &materialized, "p1-pin-1-run");
        assert_eq!(running.execution_state, GovernedExecutionState::Running);

        // ...and replay of a ledger that recorded `Running` under an older pin
        // scheme still validates, so an upgrade cannot make a ledger unloadable.
        let mut legacy = running;
        if let Some(staged) = legacy.staged_worktree.as_mut() {
            let mut digest = staged
                .shared_config_digest
                .recorded()
                .expect("pinned")
                .clone();
            digest.scheme_version =
                impulse_ops::governed_task::LEGACY_SHARED_REPOSITORY_CONFIG_SCHEME_VERSION;
            staged.shared_config_digest = SharedRepositoryConfigPin::Recorded(digest);
        }
        validate_task_history(&legacy)
            .expect("an upgraded build must still replay a ledger written before the bump");
    }

    /// The same tightening must not touch any other world scope, including the
    /// `authoritative` default every pre-ADR-0019 ledger replays under.
    #[test]
    fn test_mark_running_is_unchanged_for_an_authoritative_task() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(registration(&state, "p1-running-2"))
            .unwrap();
        assert_eq!(task.world_scope, WorldScope::Authoritative);
        let running = launch(&state, &task, "p1-running-2-run");
        assert_eq!(running.execution_state, GovernedExecutionState::Running);
        assert_eq!(
            running.launch_working_directory().unwrap(),
            running.workspace_root
        );
    }

    /// An authoritative ledger that recorded `Running` replays unchanged under
    /// the new precondition — the tightening is scoped to the staged world.
    #[test]
    fn test_an_authoritative_ledger_with_a_running_task_still_replays() {
        let (root, state) = state();
        let task = state
            .register_governed_task(registration(&state, "p1-replay-1"))
            .unwrap();
        let task = launch(&state, &task, "p1-replay-1-run");
        let task = claim(&state, &task, "p1-replay-1-claim");

        let reloaded = State::new(root.path().join("impulse-test").join(".impulse"))
            .expect("an authoritative ledger replays under the staged precondition");
        let stored = reloaded
            .get_governed_task("impulse-test", &task.id)
            .unwrap()
            .expect("the replayed task");
        assert_eq!(stored.execution_state, GovernedExecutionState::Running);
        assert_eq!(stored.world_scope, WorldScope::Authoritative);
    }

    /// Run one Git command in a fixture repository, returning trimmed stdout.
    fn run_git(repo: &std::path::Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["-c", "core.hooksPath=/dev/null"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap_or_else(|error| panic!("failed to run git {args:?}: {error}"));
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .expect("git output is UTF-8")
            .trim()
            .to_string()
    }

    /// Handed over by the daemon-wiring lane alongside its
    /// `PRODUCER_RESERVATIONS.json` fix: `.impulse/MEMORY_CANDIDATES.json` has
    /// the identical shape of gap. `impulse init` gitignores it, but the
    /// producers' cleanliness check never exempted it, so in a project whose
    /// `.impulse` namespace is *not* gitignored, recording an operator approval
    /// dirties the canonical tree — and promotion, which is only reachable
    /// after an approval, then fails on a tree the daemon dirtied itself.
    ///
    /// This drives the real chain against a real repository: register, stage
    /// with the real producer, launch, Builder commit, claim, verify, recommend,
    /// approve, promote.
    #[test]
    fn test_an_operator_approval_leaves_an_ungitignored_canonical_tree_promotable() {
        let (root, state) = state();
        let project = root.path().join("impulse-test");
        // Deliberately no `.gitignore`: this is the project shape where the
        // daemon's own runtime files are visible to Git.
        run_git(&project, &["init", "--quiet", "--initial-branch=main"]);
        run_git(&project, &["config", "user.email", "lane@example.invalid"]);
        run_git(&project, &["config", "user.name", "Memory Lane"]);
        std::fs::write(project.join("README.md"), "initial\n").unwrap();
        run_git(&project, &["add", "README.md"]);
        run_git(&project, &["commit", "--quiet", "-m", "initial"]);
        let initial = run_git(&project, &["rev-parse", "--verify", "HEAD^{commit}"]);

        let task = state
            .register_governed_task(staged_registration_at(&state, "mem-1", &initial))
            .unwrap();
        // The real producer, so the recorded pin is the real one promotion
        // compares against.
        let staged_input = crate::governed_producers::materialize_staged_worktree(&task).unwrap();
        let staged_root = std::path::PathBuf::from(&staged_input.root);
        let task = state
            .mutate_governed_task(mutation(
                &task,
                "mem-1-staged",
                GovernedTaskMutation::MaterializeStagedWorktree {
                    staged: staged_input,
                },
            ))
            .unwrap();
        let task = launch(&state, &task, "mem-1-run");

        std::fs::write(staged_root.join("feature.txt"), "builder work\n").unwrap();
        run_git(&staged_root, &["add", "feature.txt"]);
        run_git(&staged_root, &["commit", "--quiet", "-m", "builder work"]);
        let builder_commit = run_git(&staged_root, &["rev-parse", "--verify", "HEAD^{commit}"]);

        let task = staged_claim(&state, &task, "mem-1-claim", &builder_commit);
        let task = verify(
            &state,
            &task,
            "mem-1-verify",
            GovernedVerificationOutcome::Passed,
        );
        let task = recommend_accept(&state, &task, "mem-1-supervisor");
        let task = operator_decide(
            &state,
            &task,
            "mem-1-operator",
            OperatorDecisionKind::Approve,
        );
        assert_eq!(task.review_state, GovernedReviewState::Accepted);

        // Negative control: the approval really did write a file Git can see,
        // so the assertion below is about the exemption and not about a file
        // that never appeared.
        let candidates = project.join(".impulse").join("MEMORY_CANDIDATES.json");
        assert!(candidates.is_file(), "the approval records a candidate");
        assert!(
            run_git(
                &project,
                &["status", "--porcelain", "--untracked-files=all"]
            )
            .contains("MEMORY_CANDIDATES.json"),
            "an ungitignored .impulse must expose the candidate ledger to Git"
        );

        let promotion = crate::governed_producers::promote_governed_outcome(&task)
            .expect("the daemon's own runtime file must not block promotion");
        assert_eq!(
            promotion.outcome,
            GovernedPromotionOutcome::Promoted {
                promoted_revision: builder_commit.clone()
            }
        );
        assert_eq!(
            run_git(&project, &["rev-parse", "--verify", "HEAD^{commit}"]),
            builder_commit
        );
    }

    /// Third #50 P1 finding, the migration half: a ledger written before the
    /// digest scheme was versioned must still load, receipt fingerprints and
    /// all. The version field is skipped on serialization when it holds the
    /// legacy value precisely so the stored bytes — and therefore the
    /// fingerprint computed over them — are unchanged for such a record.
    #[test]
    fn test_a_ledger_written_before_the_digest_scheme_was_versioned_still_loads() {
        let (root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "p1-scheme-2"))
            .unwrap();
        let task = materialize(&state, &task, "p1-scheme-2-staged");
        let staged = task.staged_worktree.as_ref().expect("staged worktree");
        let mut legacy_digest = staged
            .shared_config_digest
            .recorded()
            .expect("a freshly materialized worktree is pinned")
            .clone();
        legacy_digest.scheme_version =
            impulse_ops::governed_task::LEGACY_SHARED_REPOSITORY_CONFIG_SCHEME_VERSION;
        let legacy_fingerprint = fingerprint_mutation(
            &task.project_id,
            &task.id,
            &GovernedTaskMutation::MaterializeStagedWorktree {
                staged: StagedWorktreeInput {
                    actor: staged.actor.clone(),
                    root: staged.root.clone(),
                    initial_subject_revision: staged.initial_subject_revision.clone(),
                    shared_config_digest: SharedRepositoryConfigPin::Recorded(legacy_digest),
                },
            },
        )
        .unwrap();

        rewrite_persisted_ledger(&state, |ledger| {
            let tasks = ledger
                .get_mut("tasks")
                .and_then(serde_json::Value::as_object_mut)
                .expect("tasks object");
            for stored in tasks.values_mut() {
                let removed = stored
                    .get_mut("staged_worktree")
                    .and_then(|staged| staged.get_mut("shared_config_digest"))
                    .and_then(|pin| pin.get_mut("recorded"))
                    .and_then(serde_json::Value::as_object_mut)
                    .expect("recorded pin object")
                    .remove("scheme_version");
                assert!(
                    removed.is_some(),
                    "the current scheme must serialize the version it used"
                );
            }
            let receipts = ledger
                .get_mut("processed_requests")
                .and_then(serde_json::Value::as_object_mut)
                .expect("receipts object");
            for receipt in receipts.values_mut() {
                let receipt = receipt.as_object_mut().expect("receipt object");
                if receipt
                    .get("resulting_revision")
                    .and_then(serde_json::Value::as_u64)
                    == Some(1)
                {
                    receipt.insert(
                        "request_fingerprint".to_string(),
                        serde_json::Value::String(legacy_fingerprint.clone()),
                    );
                }
            }
        });

        let reloaded = State::new(root.path().join("impulse-test").join(".impulse"))
            .expect("a pre-versioning ledger must not fail closed");
        let stored = reloaded
            .get_governed_task("impulse-test", &task.id)
            .unwrap()
            .expect("the task survives reload");
        let staged = stored.staged_worktree.as_ref().expect("staged worktree");
        // It loads, it is refused for promotion, and it can be reclaimed.
        assert!(staged.shared_config_digest.recorded().is_some());
        assert!(!staged.shared_config_digest.is_comparable());
        assert!(staged_worktree_is_discardable(&stored));
    }

    /// Review round 1 on PR #53: the staged `MarkRunning` precondition must be
    /// live-only. A #50-era ledger can hold exactly the shape the precondition
    /// now refuses — a staged task that reached `running` with no materialized
    /// worktree — and enforcing it during replay made `GovernedTaskLedger::load`
    /// fail on that task, taking every unrelated task in the file with it.
    ///
    /// The fixture is that ledger's shape: a real history whose `Running` event
    /// was legal when it was recorded, replayed as a staged task.
    #[test]
    fn test_a_staged_ledger_that_ran_before_materialization_still_replays() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(registration(&state, "p1-replay-staged"))
            .unwrap();
        let task = launch(&state, &task, "p1-replay-staged-run");
        let task = claim(&state, &task, "p1-replay-staged-claim");

        let mut legacy = task.clone();
        legacy.world_scope = WorldScope::StagedAuthoritative;
        assert!(legacy.staged_worktree.is_none());
        assert_eq!(legacy.execution_state, GovernedExecutionState::Running);

        validate_task_history(&legacy)
            .expect("a ledger written before the precondition existed must still replay");

        // ...while the live path still refuses the same transition.
        let fresh = state
            .register_governed_task(staged_registration(&state, "p1-replay-staged-live"))
            .unwrap();
        assert!(state
            .mutate_governed_task(mutation(
                &fresh,
                "p1-replay-staged-live-run",
                GovernedTaskMutation::MarkRunning {
                    actor: actor(GovernedActorKind::System, "impulse-daemon"),
                },
            ))
            .is_err());
    }

    /// Third #50 P1 finding: a pin recorded under the superseded sorted-listing
    /// scheme cannot be compared, so it must be as discardable as no pin at all
    /// or the operator is left with a worktree that can neither promote nor be
    /// reclaimed.
    #[test]
    fn test_a_legacy_scheme_pin_is_always_discardable() {
        let (_root, state) = state();
        let task = state
            .register_governed_task(staged_registration(&state, "p1-scheme-1"))
            .unwrap();
        let mut task = materialize(&state, &task, "p1-scheme-1-staged");
        assert!(!staged_worktree_is_discardable(&task));

        if let Some(staged) = task.staged_worktree.as_mut() {
            let mut digest = staged
                .shared_config_digest
                .recorded()
                .expect("a freshly materialized worktree is pinned")
                .clone();
            digest.scheme_version =
                impulse_ops::governed_task::LEGACY_SHARED_REPOSITORY_CONFIG_SCHEME_VERSION;
            assert!(!digest.is_current_scheme());
            staged.shared_config_digest = SharedRepositoryConfigPin::Recorded(digest);
        }
        assert!(staged_worktree_is_discardable(&task));
    }

    // ── Worker-lease fencing (blueprint 2.1 change #2) ──────────────────────

    fn running_task(state: &State, suffix: &str) -> GovernedTaskRun {
        let registered = state
            .register_governed_task(registration(state, &format!("register-{suffix}")))
            .unwrap();
        state
            .mutate_governed_task(mutation(
                &registered,
                &format!("running-{suffix}"),
                GovernedTaskMutation::MarkRunning {
                    actor: actor(GovernedActorKind::System, "desktop"),
                },
            ))
            .unwrap()
    }

    fn take_over(state: &State, task: &GovernedTaskRun, request_id: &str) -> GovernedTaskRun {
        state
            .mutate_governed_task(mutation(
                task,
                request_id,
                GovernedTaskMutation::TakeOverWorker {
                    actor: actor(GovernedActorKind::System, "impulse-daemon"),
                    reason: "worker lease expired without renewal".into(),
                },
            ))
            .unwrap()
    }

    fn fenced_claim(
        task: &GovernedTaskRun,
        request_id: &str,
        generation: Option<u64>,
    ) -> GovernedTaskMutationRequest {
        let mut request = mutation(
            task,
            request_id,
            GovernedTaskMutation::SubmitClaim {
                claim: WorkerCompletionClaimInput {
                    actor: actor(GovernedActorKind::Worker, "worker-1"),
                    summary: "implementation complete".into(),
                    subject_revision: "abc123".into(),
                    artifact_ids: vec![],
                    diff_ref: None,
                },
            },
        );
        request.fencing_generation = generation;
        request
    }

    fn expect_fenced(error: anyhow::Error) -> (PresentedGeneration, u64) {
        match error.downcast_ref::<GovernedTaskStateError>() {
            Some(GovernedTaskStateError::Fenced {
                presented, current, ..
            }) => (*presented, *current),
            _ => panic!("expected a typed Fenced error, got: {error:#}"),
        }
    }

    fn persisted_schema_version(state: &State) -> u64 {
        let path = state.storage().path(GOVERNED_TASKS_FILE);
        let ledger: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        ledger["schema_version"].as_u64().unwrap()
    }

    /// Blueprint 2.1 failure test "stale worker": worker A pauses past its
    /// lease, B takes over, A resumes. A's claim is rejected with `Fenced`
    /// even after A re-reads the task for a fresh revision, and so is
    /// verification evidence produced under A's generation. B's writes land.
    #[test]
    fn stale_worker_resumes_after_takeover_is_fenced() {
        let (_root, state) = state();
        let running = running_task(&state, "fence");
        let worker_a_generation = running.lease_generation();
        assert_eq!(worker_a_generation, 0);

        // Worker A stops renewing; the daemon hands the lease to worker B.
        let taken_over = take_over(&state, &running, "takeover-fence");
        assert_eq!(taken_over.lease_generation(), 1);
        assert_eq!(
            taken_over.events.last().unwrap().kind,
            GovernedTaskEventKind::WorkerTakenOver
        );
        assert_eq!(taken_over.execution_state, GovernedExecutionState::Running);
        assert_eq!(taken_over.review_state, GovernedReviewState::AwaitingClaim);

        // A resumes with a stale revision: fencing wins over the revision
        // conflict so A is told to stop, not to retry.
        let stale = state
            .mutate_governed_task(fenced_claim(
                &running,
                "claim-a-stale-revision",
                Some(worker_a_generation),
            ))
            .unwrap_err();
        assert_eq!(expect_fenced(stale), (PresentedGeneration::Stale(0), 1));

        // A re-reads the task (fresh revision) but still holds generation 0.
        let reread = state
            .get_governed_task("impulse-test", &running.id)
            .unwrap()
            .unwrap();
        let fenced = state
            .mutate_governed_task(fenced_claim(
                &reread,
                "claim-a-fresh-revision",
                Some(worker_a_generation),
            ))
            .unwrap_err();
        assert_eq!(expect_fenced(fenced), (PresentedGeneration::Stale(0), 1));

        // A client that predates fencing is refused once a takeover happened.
        let missing = state
            .mutate_governed_task(fenced_claim(&reread, "claim-a-no-token", None))
            .unwrap_err();
        assert_eq!(expect_fenced(missing), (PresentedGeneration::Missing, 1));

        // A cannot guess a future generation either.
        let future = state
            .mutate_governed_task(fenced_claim(&reread, "claim-a-future", Some(2)))
            .unwrap_err();
        assert_eq!(expect_fenced(future), (PresentedGeneration::Stale(2), 1));

        // Nothing A sent was recorded.
        let unchanged = state
            .get_governed_task("impulse-test", &running.id)
            .unwrap()
            .unwrap();
        assert_eq!(unchanged, taken_over);
        assert!(unchanged.claims.is_empty());

        // B, holding the current generation, claims successfully.
        let claimed = state
            .mutate_governed_task(fenced_claim(&unchanged, "claim-b", Some(1)))
            .unwrap();
        assert_eq!(
            claimed.review_state,
            GovernedReviewState::AwaitingVerification
        );

        // Verification evidence produced under A's generation is fenced too.
        let evidence = GovernedCommandEvidence {
            name: "tests".into(),
            executable: "cargo".into(),
            redacted_args: vec!["test".into()],
            command_digest: digest('a'),
            exit_code: Some(0),
            success: true,
            output_digest: digest('b'),
            output_ref: Some("evidence/tests.log".into()),
            output_bytes: 42,
            output_truncated: false,
        };
        let mut stale_verification = mutation(
            &claimed,
            "verify-a",
            GovernedTaskMutation::RecordVerification {
                verification: GovernedVerificationInput {
                    actor: actor(GovernedActorKind::Verifier, "cargo-gate"),
                    claim_id: claimed.latest_claim().unwrap().id.clone(),
                    subject_revision: "abc123".into(),
                    policy: "workspace-default".into(),
                    outcome: GovernedVerificationOutcome::Passed,
                    commands: vec![evidence],
                    artifact_ids: vec![],
                    notes: None,
                },
            },
        );
        stale_verification.fencing_generation = Some(0);
        let verification_error = state
            .mutate_governed_task(stale_verification.clone())
            .unwrap_err();
        assert_eq!(
            expect_fenced(verification_error),
            (PresentedGeneration::Stale(0), 1)
        );
        let mut current_verification = stale_verification;
        current_verification.request_id = GovernedRequestId::try_new("verify-b").unwrap();
        current_verification.fencing_generation = Some(1);
        let verified = state.mutate_governed_task(current_verification).unwrap();
        assert_eq!(
            verified.review_state,
            GovernedReviewState::AwaitingSupervisor
        );

        // The takeover survives reload: replay rebuilds it from the event and
        // the ledger is written at schema version 2.
        assert_eq!(persisted_schema_version(&state), 2);
        let base = state.storage().base_path().to_path_buf();
        drop(state);
        let reloaded = State::new(base).unwrap();
        let recovered = reloaded
            .get_governed_task("impulse-test", &verified.id)
            .unwrap()
            .unwrap();
        assert_eq!(recovered, verified);
        assert_eq!(recovered.lease_generation(), 1);
    }

    #[test]
    fn a_worker_cannot_take_over_or_raise_its_own_lease() {
        let (_root, state) = state();
        let running = running_task(&state, "self-takeover");
        let error = state
            .mutate_governed_task(mutation(
                &running,
                "takeover-by-worker",
                GovernedTaskMutation::TakeOverWorker {
                    actor: actor(GovernedActorKind::Worker, "worker-1"),
                    reason: "I would like a fresh lease".into(),
                },
            ))
            .unwrap_err();
        assert!(
            error.to_string().contains("only the daemon or an operator"),
            "unexpected error: {error:#}"
        );
        let unchanged = state
            .get_governed_task("impulse-test", &running.id)
            .unwrap()
            .unwrap();
        assert_eq!(unchanged.lease_generation(), 0);
    }

    #[test]
    fn takeover_requires_a_running_unsettled_run() {
        let (_root, state) = state();
        let registered = state
            .register_governed_task(registration(&state, "register-not-running"))
            .unwrap();
        let error = state
            .mutate_governed_task(mutation(
                &registered,
                "takeover-not-running",
                GovernedTaskMutation::TakeOverWorker {
                    actor: actor(GovernedActorKind::Operator, "james"),
                    reason: "no worker yet".into(),
                },
            ))
            .unwrap_err();
        assert!(error.to_string().contains("only while the run is running"));

        let accepted = accept_run(&state, "settled-takeover");
        let error = state
            .mutate_governed_task(mutation(
                &accepted,
                "takeover-settled",
                GovernedTaskMutation::TakeOverWorker {
                    actor: actor(GovernedActorKind::Operator, "james"),
                    reason: "too late".into(),
                },
            ))
            .unwrap_err();
        assert!(error.to_string().contains("settled review"));
    }

    /// Review on #140: the under-review rule ran during replay too, so a
    /// ledger written before it that holds such a takeover failed
    /// `State::new` for the whole project.
    #[test]
    fn a_takeover_recorded_under_review_still_replays() {
        let (_root, state) = state();
        let running = running_task(&state, "replay-under-review");
        let mut claimed = state
            .mutate_governed_task(fenced_claim(&running, "claim-replay", None))
            .unwrap();
        assert_eq!(
            claimed.review_state,
            GovernedReviewState::AwaitingVerification
        );
        let takeover = || GovernedTaskMutation::TakeOverWorker {
            actor: actor(GovernedActorKind::Operator, "james"),
            reason: "recorded before the rule".into(),
        };
        let now = "2026-10-23T00:00:00Z";
        let next_revision = claimed.revision + 1;
        let live = apply_mutation(
            &mut claimed.clone(),
            takeover(),
            next_revision,
            MutationContext::live(now, OperatorAuthentication::Declared),
        );
        assert!(live.is_err(), "a live takeover under review is refused");
        let replayed = apply_mutation(
            &mut claimed,
            takeover(),
            next_revision,
            MutationContext {
                now,
                operator_authentication: OperatorAuthentication::Declared,
                replay_claim: None,
                is_replay: true,
            },
        );
        assert!(replayed.is_ok(), "replay must reproduce it: {replayed:?}");
        assert_eq!(claimed.lease_generation(), 1);
    }

    #[test]
    fn fenced_error_display_names_what_was_presented() {
        let task_id = GovernedTaskId::try_new("task-fenced").unwrap();
        let stale = GovernedTaskStateError::Fenced {
            task_id: task_id.clone(),
            presented: PresentedGeneration::Stale(0),
            current: 1,
        };
        assert_eq!(
            stale.to_string(),
            "governed task `task-fenced` write fenced: presented lease generation 0, current generation 1"
        );
        let missing = GovernedTaskStateError::Fenced {
            task_id,
            presented: PresentedGeneration::Missing,
            current: 2,
        };
        assert!(missing
            .to_string()
            .contains("presented lease generation none, current generation 2"));
    }

    /// Review on #140: a takeover while a claim was under review left the old
    /// generation's claim in the pipeline with no worker left to fence.
    #[test]
    fn takeover_is_refused_while_a_claim_is_under_review() {
        let (_root, state) = state();
        let running = running_task(&state, "takeover-under-review");
        let claimed = state
            .mutate_governed_task(fenced_claim(&running, "claim-under-review", None))
            .unwrap();
        assert_eq!(
            claimed.review_state,
            GovernedReviewState::AwaitingVerification
        );
        let error = state
            .mutate_governed_task(mutation(
                &claimed,
                "takeover-under-review",
                GovernedTaskMutation::TakeOverWorker {
                    actor: actor(GovernedActorKind::Operator, "james"),
                    reason: "worker went quiet".into(),
                },
            ))
            .unwrap_err();
        assert!(
            error.to_string().contains("a claim is under review"),
            "unexpected error: {error:#}"
        );
        let unchanged = state
            .get_governed_task("impulse-test", &claimed.id)
            .unwrap()
            .unwrap();
        assert_eq!(unchanged.lease_generation(), 0);
        assert_eq!(unchanged.revision, claimed.revision);
    }

    /// Compatibility: a ledger that never saw a takeover is still written at
    /// schema version 1, and unfenced (pre-fencing) clients keep working.
    #[test]
    fn a_ledger_without_takeovers_stays_at_schema_v1_and_admits_legacy_clients() {
        let (_root, state) = state();
        let accepted = accept_run(&state, "legacy");
        assert!(accepted.is_accepted());
        assert_eq!(accepted.lease_generation(), 0);
        assert_eq!(persisted_schema_version(&state), 1);
    }

    #[test]
    fn a_v1_ledger_that_records_a_takeover_is_refused_at_load() {
        let (_root, state) = state();
        let running = running_task(&state, "forged-v1");
        take_over(&state, &running, "takeover-forged-v1");
        rewrite_persisted_ledger(&state, |ledger| {
            ledger["schema_version"] = serde_json::json!(1);
        });
        let base = state.storage().base_path().to_path_buf();
        drop(state);
        let error = reload_error(base, "a v1 ledger cannot hold a takeover");
        assert!(
            format!("{error:#}").contains("require version 2"),
            "unexpected error: {error:#}"
        );
    }

    // ── Promises: claimed vs evidenced (blueprint 2.1 change #4) ────────────

    /// Blueprint 2.1 failure test "false completion": a failed tool run is
    /// injected while the worker claims "done". The promise's evidenced status
    /// stays `open` and the run reports claimed-vs-evidenced divergence; only
    /// a passing verifier record keeps the promise.
    #[test]
    fn a_failed_run_under_a_done_claim_leaves_the_promise_open_and_divergent() {
        let (_root, state) = state();
        let registered = state
            .register_governed_task(registration(&state, "register-promise"))
            .unwrap();
        let running = state
            .mutate_governed_task(mutation(
                &registered,
                "running-promise",
                GovernedTaskMutation::MarkRunning {
                    actor: actor(GovernedActorKind::System, "desktop"),
                },
            ))
            .unwrap();
        assert!(running.promises().is_empty());
        assert!(running.claim_evidence_divergence().is_none());

        // The worker says it is done...
        let claimed = claim(&state, &running, "claim-promise");
        let promise = claimed
            .claim_evidence_divergence()
            .expect("unverified claim diverges");
        assert_eq!(promise.claimed_status, PromiseClaimedStatus::Done);
        assert_eq!(promise.evidenced_status, PromiseEvidencedStatus::Open);
        assert!(promise.evidence.is_empty());

        // ...but the verification run fails.
        let failed = verify(
            &state,
            &claimed,
            "verify-promise-failed",
            GovernedVerificationOutcome::Failed,
        );
        let promise = failed
            .claim_evidence_divergence()
            .expect("a failed run must not close a done claim");
        assert_eq!(promise.evidenced_status, PromiseEvidencedStatus::Open);
        assert_eq!(
            promise.latest_evidence_outcome,
            Some(GovernedVerificationOutcome::Failed)
        );
        assert_eq!(promise.evidence.len(), 1);
        // The worker's own record still says done; the evidence disagrees.
        assert_eq!(
            failed.latest_claim().unwrap().summary,
            "implementation complete"
        );

        // A new claim supersedes the old promise; a passing verification by
        // the verifier is the only thing that keeps it.
        let reclaimed = claim(&state, &failed, "claim-promise-2");
        let verified = verify(
            &state,
            &reclaimed,
            "verify-promise-passed",
            GovernedVerificationOutcome::Passed,
        );
        let promises = verified.promises();
        assert_eq!(promises.len(), 2);
        assert!(promises[0].superseded);
        assert_eq!(promises[0].evidenced_status, PromiseEvidencedStatus::Open);
        assert!(!promises[1].superseded);
        assert_eq!(promises[1].evidenced_status, PromiseEvidencedStatus::Kept);
        assert!(verified.claim_evidence_divergence().is_none());
    }

    /// Only verifier evidence about the promised subject counts. A record that
    /// names the claim but comes from anyone else, or verifies a different
    /// revision, cannot set `evidenced_status` (defense in depth: the ledger
    /// already refuses a non-verifier verification).
    #[test]
    fn evidence_from_a_non_verifier_or_another_revision_cannot_keep_a_promise() {
        let (_root, state) = state();
        let registered = state
            .register_governed_task(registration(&state, "register-forged-evidence"))
            .unwrap();
        let running = state
            .mutate_governed_task(mutation(
                &registered,
                "running-forged-evidence",
                GovernedTaskMutation::MarkRunning {
                    actor: actor(GovernedActorKind::System, "desktop"),
                },
            ))
            .unwrap();
        let claimed = claim(&state, &running, "claim-forged-evidence");
        let passed = verify(
            &state,
            &claimed,
            "verify-forged-evidence",
            GovernedVerificationOutcome::Passed,
        );
        assert!(passed.claim_evidence_divergence().is_none());

        // The worker cannot record its own evidence through the ledger.
        let mut by_worker = passed.clone();
        by_worker.verifications[0].actor = actor(GovernedActorKind::Worker, "worker-1");
        assert_eq!(
            by_worker.promises()[0].evidenced_status,
            PromiseEvidencedStatus::Open
        );
        assert!(by_worker.claim_evidence_divergence().is_some());

        let mut other_revision = passed;
        other_revision.verifications[0].subject_revision = "def456".into();
        assert_eq!(
            other_revision.promises()[0].evidenced_status,
            PromiseEvidencedStatus::Open
        );
    }
}
