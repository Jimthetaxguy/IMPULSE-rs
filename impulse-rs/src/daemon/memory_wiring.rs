//! Daemon endpoints for the accepted-run memory review queue (ADR-0020).
//!
//! Two requests reach the state layer that ADR-0020 built:
//!
//! - `ListMemoryCandidates` reads the queue together with the ledger revision
//!   a decision must name. Read-only, and open to every connection class: the
//!   same candidates already reach any connection through the workbench
//!   snapshot.
//! - `DecideMemoryCandidate` promotes or dismisses one pending candidate. It
//!   is operator-class only and refused *before any state read*, exactly like
//!   `RecordOperatorDecision`, so a non-operator connection learns nothing and
//!   leaves the ledger, the log and the projection byte-identical. The
//!   decision's `OperatorAuthentication` is stamped from the connection class,
//!   never read from the request (ADR-0018).
//!
//! After a promotion the daemon reindexes promoted memory so the record is
//! searchable by `memory_search` straight away. The reindex runs outside the
//! ledger lock and is best-effort: its failure is reported on the ack and
//! leaves the index marked dirty, but never undoes a committed decision.

use anyhow::{Context, Result};
use impulse_ops::memory_wiring::{
    DecideMemoryCandidateAck, DecideMemoryCandidateRequest, ListMemoryCandidatesRequest,
    MemoryCandidateReviewSnapshot,
};

use super::actor_provenance::ConnectionClass;
use super::governed_wiring::require_operator_class;
use super::protocol::{
    respond_err, respond_error_chain, respond_ok, DaemonRequest, DaemonResponse,
};
use crate::state::SharedState;

async fn list_memory_candidates(
    state: &SharedState,
    request: ListMemoryCandidatesRequest,
) -> Result<MemoryCandidateReviewSnapshot> {
    let state = state.clone();
    tokio::task::spawn_blocking(move || state.memory_candidate_review_snapshot(&request.project_id))
        .await
        .context("memory candidate review worker panicked")?
}

async fn decide_memory_candidate(
    state: &SharedState,
    request: DecideMemoryCandidateRequest,
    connection_class: ConnectionClass,
) -> Result<DecideMemoryCandidateAck> {
    // Before any state read: a refused request must not reveal whether the
    // candidate exists, nor touch the ledger.
    require_operator_class(connection_class, "DecideMemoryCandidate")?;
    let authentication = connection_class.operator_authentication();
    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        let outcome = state.decide_memory_candidate(
            request.decision,
            authentication,
            &impulse_ops::now_rfc3339(),
        )?;
        let (indexed_records, index_error) = if outcome.retrieval_index_dirty {
            match state.index_promoted_memory_records(&impulse_ops::now_rfc3339()) {
                Ok(count) => (Some(count), None),
                Err(error) => {
                    tracing::warn!(
                        error = %format!("{error:#}"),
                        "promoted memory reindex failed; the index stays marked dirty"
                    );
                    (None, Some(format!("{error:#}")))
                }
            }
        } else {
            (None, None)
        };
        Ok(DecideMemoryCandidateAck {
            outcome,
            indexed_records,
            index_error,
        })
    })
    .await
    .context("memory candidate decision worker panicked")?
}

/// Entry point for the two memory review endpoints.
pub(crate) async fn handle_memory_review_request(
    request: DaemonRequest,
    state: &SharedState,
    connection_class: ConnectionClass,
) -> DaemonResponse {
    let result = match request {
        DaemonRequest::ListMemoryCandidates { request } => list_memory_candidates(state, request)
            .await
            .map(|snapshot| respond_ok(&snapshot)),
        DaemonRequest::DecideMemoryCandidate { request } => {
            decide_memory_candidate(state, request, connection_class)
                .await
                .map(|ack| respond_ok(&ack))
        }
        _ => return respond_err("Internal routing error: not a memory review request"),
    };
    match result {
        Ok(response) => response,
        Err(error) => respond_error_chain(&error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use impulse_ops::governed_task::{
        GovernedActor, GovernedActorKind, GovernedRequestId, OperatorAuthentication,
    };
    use impulse_ops::memory_candidate::MemoryCandidateId;
    use impulse_ops::memory_wiring::{MemoryCandidateDecisionInput, MemoryCandidateDecisionKind};

    use crate::state::test_support::{accept_run, state};

    fn decision(
        project_id: &str,
        candidate_id: &MemoryCandidateId,
        request_id: &str,
        revision: u64,
        kind: MemoryCandidateDecisionKind,
    ) -> DecideMemoryCandidateRequest {
        DecideMemoryCandidateRequest {
            decision: MemoryCandidateDecisionInput {
                request_id: GovernedRequestId::try_new(request_id).unwrap(),
                project_id: project_id.to_string(),
                candidate_id: candidate_id.clone(),
                decision: kind,
                actor: GovernedActor {
                    kind: GovernedActorKind::Operator,
                    id: "operator".to_string(),
                },
                expected_ledger_revision: revision,
            },
        }
    }

    fn snapshot_of(state: &SharedState) -> MemoryCandidateReviewSnapshot {
        state
            .memory_candidate_review_snapshot(&state.governed_project_id())
            .unwrap()
    }

    /// Bytes of every file the decision path writes, so a refusal can be
    /// shown to have left them untouched.
    fn memory_files(state: &SharedState) -> Vec<(String, Option<Vec<u8>>)> {
        [
            "MEMORY_CANDIDATES.json",
            "MEMORY.jsonl",
            "GENOME_PROJECTION.md",
            "MEMORY_INDEX.json",
        ]
        .iter()
        .map(|name| {
            (
                (*name).to_string(),
                std::fs::read(state.storage().path(name)).ok(),
            )
        })
        .collect()
    }

    #[tokio::test]
    async fn test_decide_memory_candidate_non_operator_is_refused_before_any_write() {
        let (_root, state) = state();
        accept_run(&state, "one");
        let snapshot = snapshot_of(&state);
        let candidate_id = snapshot.candidates[0].id.clone();
        let before = memory_files(&state);

        let error = decide_memory_candidate(
            &state,
            decision(
                &snapshot.project_id,
                &candidate_id,
                "decide-refused",
                snapshot.ledger_revision,
                MemoryCandidateDecisionKind::Promote,
            ),
            ConnectionClass::NonOperator,
        )
        .await
        .expect_err("a non-operator connection must not promote memory");

        assert!(error.to_string().contains("operator-class connection"));
        assert!(error.to_string().contains("DecideMemoryCandidate"));
        assert_eq!(memory_files(&state), before);
        assert_eq!(snapshot_of(&state).pending().count(), 1);
    }

    #[tokio::test]
    async fn test_decide_memory_candidate_promote_stamps_capability_and_indexes() {
        let (_root, state) = state();
        accept_run(&state, "one");
        let snapshot = snapshot_of(&state);
        let candidate_id = snapshot.candidates[0].id.clone();

        let ack = decide_memory_candidate(
            &state,
            decision(
                &snapshot.project_id,
                &candidate_id,
                "decide-promote",
                snapshot.ledger_revision,
                MemoryCandidateDecisionKind::Promote,
            ),
            ConnectionClass::Operator,
        )
        .await
        .unwrap();

        assert_eq!(
            ack.outcome.decision.authentication,
            OperatorAuthentication::CapabilityAuthenticated
        );
        assert!(ack.outcome.record.is_some());
        assert_eq!(ack.indexed_records, Some(1));
        assert_eq!(ack.index_error, None);
        // The daemon reindexed, so the record is searchable and the marker is
        // clean again.
        assert!(!state.memory_retrieval_index_is_dirty().unwrap());
        let after = snapshot_of(&state);
        assert_eq!(after.ledger_revision, snapshot.ledger_revision + 1);
        assert_eq!(after.promoted_record_count, 1);
    }

    #[tokio::test]
    async fn test_decide_memory_candidate_dismiss_writes_no_record_and_skips_reindex() {
        let (_root, state) = state();
        accept_run(&state, "one");
        let snapshot = snapshot_of(&state);
        let candidate_id = snapshot.candidates[0].id.clone();

        let ack = decide_memory_candidate(
            &state,
            decision(
                &snapshot.project_id,
                &candidate_id,
                "decide-dismiss",
                snapshot.ledger_revision,
                MemoryCandidateDecisionKind::Dismiss {
                    reason: "already covered by the ADR".to_string(),
                },
            ),
            ConnectionClass::Operator,
        )
        .await
        .unwrap();

        assert!(ack.outcome.record.is_none());
        assert_eq!(ack.indexed_records, None);
        assert_eq!(snapshot_of(&state).promoted_record_count, 0);
    }

    #[tokio::test]
    async fn test_decide_memory_candidate_stale_revision_is_refused() {
        let (_root, state) = state();
        accept_run(&state, "one");
        let snapshot = snapshot_of(&state);
        let candidate_id = snapshot.candidates[0].id.clone();

        let error = decide_memory_candidate(
            &state,
            decision(
                &snapshot.project_id,
                &candidate_id,
                "decide-stale",
                snapshot.ledger_revision + 5,
                MemoryCandidateDecisionKind::Promote,
            ),
            ConnectionClass::Operator,
        )
        .await
        .expect_err("a decision planned against another revision is refused");
        assert!(format!("{error:#}").contains("revision conflict"));
    }

    #[tokio::test]
    async fn test_handle_memory_review_request_lists_for_any_connection() {
        let (_root, state) = state();
        accept_run(&state, "one");
        let response = handle_memory_review_request(
            DaemonRequest::ListMemoryCandidates {
                request: ListMemoryCandidatesRequest {
                    project_id: state.governed_project_id(),
                },
            },
            &state,
            ConnectionClass::NonOperator,
        )
        .await;
        let DaemonResponse::Ok { result } = response else {
            panic!("listing the queue is open to every connection: {response:?}");
        };
        let snapshot: MemoryCandidateReviewSnapshot = serde_json::from_value(result).unwrap();
        assert_eq!(snapshot.pending().count(), 1);
    }

    #[tokio::test]
    async fn test_handle_memory_review_request_wrong_project_is_an_error() {
        let (_root, state) = state();
        let response = handle_memory_review_request(
            DaemonRequest::ListMemoryCandidates {
                request: ListMemoryCandidatesRequest {
                    project_id: "someone-else".to_string(),
                },
            },
            &state,
            ConnectionClass::Operator,
        )
        .await;
        assert!(matches!(response, DaemonResponse::Error { .. }));
    }
}
