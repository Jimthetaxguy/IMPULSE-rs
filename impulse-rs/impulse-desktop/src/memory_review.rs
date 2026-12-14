//! Operator Promote/Dismiss for accepted-run memory candidates (ADR-0020).
//!
//! The Memory view sends a [`MemoryCandidateDecisionUiRequest`]: which
//! candidate, and promote or dismiss-with-reason. It deliberately carries no
//! ledger revision and no actor. The runtime reads the current review queue
//! from the daemon immediately before deciding, takes the compare-and-swap
//! revision from that read, and names the local operator as the actor. The
//! daemon stamps how the operator was authenticated from the connection class
//! (ADR-0018); nothing here can assert it.
//!
//! The helpers in this module are pure so the request composition and the
//! acknowledgement checks are testable without a daemon.

use impulse_ops::governed_task::{GovernedActor, GovernedActorKind, GovernedRequestId};
use impulse_ops::memory_candidate::{AcceptedRunMemoryCandidate, MemoryCandidateId};
use impulse_ops::memory_wiring::{
    DecideMemoryCandidateAck, DecideMemoryCandidateRequest, MemoryCandidateDecisionInput,
    MemoryCandidateDecisionKind, MemoryCandidateReviewSnapshot,
};
use serde::{Deserialize, Serialize};

/// Actor id the cockpit records on a memory decision, matching the id the
/// operator board uses for governed-task decisions.
pub const MEMORY_REVIEW_OPERATOR_ID: &str = "local-operator-ui";

/// How many times the runtime re-reads the queue after a ledger revision
/// conflict before giving up. Another decision landing between the read and
/// the write is the only expected cause.
pub const MEMORY_DECISION_ATTEMPTS: usize = 3;

/// What the Memory view sends when the operator presses Promote or confirms a
/// dismissal.
///
/// `request_id` is minted once per press and reused across the runtime's
/// conflict retries and the transport's resend, so a decision whose response
/// was lost is replayed from the daemon's receipt rather than applied twice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryCandidateDecisionUiRequest {
    pub request_id: GovernedRequestId,
    pub project_id: String,
    pub candidate_id: MemoryCandidateId,
    pub decision: MemoryCandidateDecisionKind,
}

impl MemoryCandidateDecisionUiRequest {
    /// A promotion request for `candidate`, or `None` when it is no longer
    /// pending (the view offers no control for a decided candidate).
    pub fn promote(candidate: &AcceptedRunMemoryCandidate) -> Option<Self> {
        Self::new(candidate, MemoryCandidateDecisionKind::Promote)
    }

    /// A dismissal request for `candidate`, or `None` when it is no longer
    /// pending or `reason` would be refused (blank, NUL, or over the wire
    /// bound). The reason is trimmed: it is the only surviving account of why
    /// an accepted run was refused, so stray whitespace is not worth keeping.
    pub fn dismiss(candidate: &AcceptedRunMemoryCandidate, reason: &str) -> Option<Self> {
        Self::new(
            candidate,
            MemoryCandidateDecisionKind::Dismiss {
                reason: reason.trim().to_string(),
            },
        )
    }

    fn new(
        candidate: &AcceptedRunMemoryCandidate,
        decision: MemoryCandidateDecisionKind,
    ) -> Option<Self> {
        if !candidate.status.is_pending() || decision.validate().is_err() {
            return None;
        }
        let request_id = GovernedRequestId::try_new(format!(
            "ui-memory-{}-{}",
            decision.label(),
            uuid::Uuid::new_v4()
        ))
        .ok()?;
        Some(Self {
            request_id,
            project_id: candidate.project_id.clone(),
            candidate_id: candidate.id.clone(),
            decision,
        })
    }
}

/// Whether a dismissal reason typed into the view would be accepted.
pub fn dismissal_reason_is_valid(reason: &str) -> bool {
    MemoryCandidateDecisionKind::Dismiss {
        reason: reason.trim().to_string(),
    }
    .validate()
    .is_ok()
}

/// Build the daemon request for `request` against a fresh `review` read.
///
/// Refuses, without contacting the daemon, a read for another project, a
/// candidate the read does not contain, and a candidate that is already
/// decided: the operator is told which, instead of a generic daemon error.
pub fn compose_decision(
    request: &MemoryCandidateDecisionUiRequest,
    review: &MemoryCandidateReviewSnapshot,
) -> Result<DecideMemoryCandidateRequest, String> {
    if review.project_id != request.project_id {
        return Err(format!(
            "memory review read project `{}` but the decision names project `{}`",
            review.project_id, request.project_id
        ));
    }
    let candidate = review
        .candidates
        .iter()
        .find(|candidate| candidate.id == request.candidate_id)
        .ok_or_else(|| {
            format!(
                "memory candidate `{}` is not in the project's review queue",
                request.candidate_id
            )
        })?;
    if !candidate.status.is_pending() {
        return Err(format!(
            "memory candidate `{}` was already {}; a review decision is terminal",
            request.candidate_id,
            status_word(candidate)
        ));
    }
    let decision = MemoryCandidateDecisionInput {
        request_id: request.request_id.clone(),
        project_id: request.project_id.clone(),
        candidate_id: request.candidate_id.clone(),
        decision: request.decision.clone(),
        actor: GovernedActor {
            kind: GovernedActorKind::Operator,
            id: MEMORY_REVIEW_OPERATOR_ID.to_string(),
        },
        expected_ledger_revision: review.ledger_revision,
    };
    decision
        .validate()
        .map_err(|error| format!("invalid memory candidate decision: {error}"))?;
    Ok(DecideMemoryCandidateRequest { decision })
}

/// Check that an acknowledgement answers the decision that was asked for.
///
/// A daemon bug or a crossed response must not be shown to the operator as
/// the outcome of the button they pressed.
pub fn check_decision_ack(
    request: &MemoryCandidateDecisionUiRequest,
    ack: &DecideMemoryCandidateAck,
) -> Result<(), String> {
    let decision = &ack.outcome.decision;
    if decision.candidate_id != request.candidate_id
        || ack.outcome.candidate.id != request.candidate_id
    {
        return Err("daemon acknowledged a decision for a different memory candidate".to_string());
    }
    if decision.decision.label() != request.decision.label() {
        return Err(format!(
            "daemon acknowledged a {} but the operator asked to {}",
            decision.decision.label(),
            request.decision.label()
        ));
    }
    if decision.request_id != request.request_id {
        return Err("daemon acknowledged a different memory decision request".to_string());
    }
    Ok(())
}

fn status_word(candidate: &AcceptedRunMemoryCandidate) -> &'static str {
    use impulse_ops::memory_candidate::MemoryCandidateStatus;
    match candidate.status {
        MemoryCandidateStatus::PendingReview => "pending",
        MemoryCandidateStatus::Promoted { .. } => "promoted",
        MemoryCandidateStatus::Dismissed { .. } => "dismissed",
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use impulse_ops::memory_candidate::MemoryCandidateStatus;
    use impulse_ops::memory_wiring::{MemoryCandidateDecision, MemoryCandidateDecisionOutcome};

    pub(crate) fn candidate(fill: char) -> AcceptedRunMemoryCandidate {
        use impulse_ops::governed_task::{GovernedRecordId, GovernedTaskId};
        use impulse_ops::memory_candidate::{
            AcceptedRunSourceAssurance, ACCEPTED_RUN_MEMORY_CANDIDATE_SCHEMA_VERSION,
            ACCEPTED_RUN_MEMORY_DERIVATION_VERSION,
        };
        AcceptedRunMemoryCandidate {
            id: MemoryCandidateId::try_new(format!(
                "memory-candidate-{}",
                fill.to_string().repeat(64)
            ))
            .unwrap(),
            schema_version: ACCEPTED_RUN_MEMORY_CANDIDATE_SCHEMA_VERSION,
            derivation_version: ACCEPTED_RUN_MEMORY_DERIVATION_VERSION,
            status: MemoryCandidateStatus::PendingReview,
            project_id: "demo".to_string(),
            workspace_root: "/tmp/demo".to_string(),
            governed_task_id: GovernedTaskId::try_new("task-memory").unwrap(),
            accepted_task_revision: 3,
            task: "Ship the memory review queue".to_string(),
            acceptance_criteria: vec!["Decisions are terminal".to_string()],
            proposed_summary: "Accepted outcome pending review.".to_string(),
            runtime_id: "codex".to_string(),
            agent_id: "builder-01".to_string(),
            session_id: None,
            verification_profile: None,
            verification_policy: "rust_workspace_v1".to_string(),
            subject_revision: "a".repeat(40),
            claim_id: GovernedRecordId::try_new("claim-01").unwrap(),
            verification_id: GovernedRecordId::try_new("verification-01").unwrap(),
            supervisor_verdict_id: GovernedRecordId::try_new("verdict-01").unwrap(),
            operator_decision_id: GovernedRecordId::try_new("decision-01").unwrap(),
            claimed_artifact_ids: Vec::new(),
            verification_artifact_ids: Vec::new(),
            commands: Vec::new(),
            source_assurance: AcceptedRunSourceAssurance::DaemonProfiledEvidenceDeclaredOperator,
            source_digest: format!("sha256-v1:{}", "d".repeat(64)),
            staged_at: "2026-12-13T06:00:00Z".to_string(),
        }
    }

    pub(crate) fn review(
        ledger_revision: u64,
        candidates: Vec<AcceptedRunMemoryCandidate>,
    ) -> MemoryCandidateReviewSnapshot {
        MemoryCandidateReviewSnapshot {
            project_id: "demo".to_string(),
            ledger_revision,
            candidates,
            promoted_record_count: 0,
            retrieval_index_dirty: false,
        }
    }

    pub(crate) fn ack_for(request: &DecideMemoryCandidateRequest) -> DecideMemoryCandidateAck {
        let input = &request.decision;
        let mut decided = candidate('a');
        decided.id = input.candidate_id.clone();
        decided.status = MemoryCandidateStatus::Dismissed {
            reason: "test".to_string(),
            decided_at: "2026-12-13T07:00:00Z".to_string(),
            decided_by: input.actor.clone(),
        };
        DecideMemoryCandidateAck {
            outcome: MemoryCandidateDecisionOutcome {
                decision: MemoryCandidateDecision {
                    request_id: input.request_id.clone(),
                    candidate_id: input.candidate_id.clone(),
                    decision: input.decision.clone(),
                    actor: input.actor.clone(),
                    authentication: Default::default(),
                    decided_at: "2026-12-13T07:00:00Z".to_string(),
                    based_on_ledger_revision: input.expected_ledger_revision,
                    resulting_ledger_revision: input.expected_ledger_revision + 1,
                    record_id: None,
                },
                candidate: decided,
                record: None,
                replayed: false,
                projection_digest: "digest".to_string(),
                retrieval_index_dirty: false,
            },
            indexed_records: None,
            index_error: None,
        }
    }

    fn decided(fill: char) -> AcceptedRunMemoryCandidate {
        let mut candidate = candidate(fill);
        candidate.status = MemoryCandidateStatus::Dismissed {
            reason: "superseded".to_string(),
            decided_at: "2026-12-13T07:00:00Z".to_string(),
            decided_by: GovernedActor {
                kind: GovernedActorKind::Operator,
                id: MEMORY_REVIEW_OPERATOR_ID.to_string(),
            },
        };
        candidate
    }

    #[test]
    fn test_constructors_refuse_decided_candidates_and_bad_reasons() {
        let pending = candidate('a');
        let promote = MemoryCandidateDecisionUiRequest::promote(&pending).unwrap();
        assert_eq!(promote.decision, MemoryCandidateDecisionKind::Promote);
        assert_eq!(promote.project_id, "demo");
        assert!(promote
            .request_id
            .as_str()
            .starts_with("ui-memory-promote-"));

        let dismiss =
            MemoryCandidateDecisionUiRequest::dismiss(&pending, "  not useful \n").unwrap();
        assert_eq!(
            dismiss.decision,
            MemoryCandidateDecisionKind::Dismiss {
                reason: "not useful".to_string()
            }
        );
        // Each press mints its own idempotency key.
        assert_ne!(
            MemoryCandidateDecisionUiRequest::promote(&pending)
                .unwrap()
                .request_id,
            promote.request_id
        );

        assert!(MemoryCandidateDecisionUiRequest::dismiss(&pending, "   ").is_none());
        assert!(MemoryCandidateDecisionUiRequest::dismiss(&pending, "nul\0byte").is_none());
        assert!(MemoryCandidateDecisionUiRequest::promote(&decided('b')).is_none());
        assert!(MemoryCandidateDecisionUiRequest::dismiss(&decided('b'), "late").is_none());

        assert!(dismissal_reason_is_valid("keep it out"));
        assert!(!dismissal_reason_is_valid(""));
    }

    #[test]
    fn test_ui_request_refuses_caller_asserted_fields() {
        let request = MemoryCandidateDecisionUiRequest::promote(&candidate('a')).unwrap();
        let mut value = serde_json::to_value(&request).unwrap();
        value["actor"] = serde_json::json!({ "kind": "operator", "id": "someone-else" });
        assert!(serde_json::from_value::<MemoryCandidateDecisionUiRequest>(value).is_err());
    }

    #[test]
    fn test_compose_decision_takes_revision_from_the_read_and_names_the_operator() {
        let request = MemoryCandidateDecisionUiRequest::promote(&candidate('a')).unwrap();
        let composed = compose_decision(&request, &review(7, vec![candidate('a')])).unwrap();
        let input = composed.decision;
        assert_eq!(input.expected_ledger_revision, 7);
        assert_eq!(input.request_id, request.request_id);
        assert_eq!(input.candidate_id, request.candidate_id);
        assert_eq!(input.actor.kind, GovernedActorKind::Operator);
        assert_eq!(input.actor.id, MEMORY_REVIEW_OPERATOR_ID);
    }

    #[test]
    fn test_compose_decision_refuses_missing_decided_and_foreign_project() {
        let request = MemoryCandidateDecisionUiRequest::promote(&candidate('a')).unwrap();

        let missing = compose_decision(&request, &review(1, vec![candidate('b')])).unwrap_err();
        assert!(
            missing.contains("not in the project's review queue"),
            "{missing}"
        );

        let mut already = decided('a');
        already.id = request.candidate_id.clone();
        let terminal = compose_decision(&request, &review(1, vec![already])).unwrap_err();
        assert!(terminal.contains("already dismissed"), "{terminal}");

        let mut foreign = review(1, vec![candidate('a')]);
        foreign.project_id = "other".to_string();
        let project = compose_decision(&request, &foreign).unwrap_err();
        assert!(project.contains("names project `demo`"), "{project}");
    }

    #[test]
    fn test_check_decision_ack_rejects_crossed_acknowledgements() {
        let request = MemoryCandidateDecisionUiRequest::dismiss(&candidate('a'), "noise").unwrap();
        let composed = compose_decision(&request, &review(3, vec![candidate('a')])).unwrap();
        let ack = ack_for(&composed);
        check_decision_ack(&request, &ack).unwrap();

        let mut other_candidate = ack.clone();
        other_candidate.outcome.candidate.id = candidate('c').id;
        assert!(check_decision_ack(&request, &other_candidate)
            .unwrap_err()
            .contains("different memory candidate"));

        let mut other_kind = ack.clone();
        other_kind.outcome.decision.decision = MemoryCandidateDecisionKind::Promote;
        assert!(check_decision_ack(&request, &other_kind)
            .unwrap_err()
            .contains("acknowledged a promote"));

        let mut other_request = ack;
        other_request.outcome.decision.request_id =
            GovernedRequestId::try_new("ui-memory-dismiss-elsewhere").unwrap();
        assert!(check_decision_ack(&request, &other_request)
            .unwrap_err()
            .contains("different memory decision request"));
    }
}
