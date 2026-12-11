//! Wire contract for scoped memory promotion and dismissal (ADR-0020).
//!
//! This module is deliberately request-types-only. It exists so the daemon lane
//! can add a `DecideMemoryCandidate` endpoint, and the Dioxus lane an operator
//! Promote/Dismiss control, without editing the state or candidate-contract
//! files this decision's lane owns.
//!
//! The authorization shape follows ADR-0018 exactly: the input carries **no**
//! authentication field. A client cannot assert how it was authenticated; the
//! daemon stamps [`OperatorAuthentication`] onto the persisted decision from
//! the connection class the request arrived on, the same way it does for
//! `OperatorDecisionInput` / `OperatorDecision`.

use serde::{Deserialize, Serialize};

use crate::governed_task::{GovernedActor, GovernedRequestId, OperatorAuthentication};
use crate::memory_candidate::{
    AcceptedRunMemoryCandidate, MemoryCandidateId, MemoryRecord, MemoryRecordId,
};

/// Longest accepted dismissal reason on the wire. Mirrors the ledger-side
/// bound so an over-long reason is refused before it reaches state.
pub const MAX_DISMISSAL_REASON_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MemoryWiringContractError {
    #[error("invalid memory candidate decision field `{field}`: {message}")]
    InvalidField {
        field: &'static str,
        message: String,
    },
}

/// What an operator decided about one pending candidate.
///
/// `Dismiss` carries the reason inline rather than as a sibling `Option<String>`
/// so the type system, not a runtime check, makes "dismissed without a reason"
/// unrepresentable. A dismissal leaves no durable record behind, so its reason
/// is the only surviving account of why an accepted run was refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum MemoryCandidateDecisionKind {
    Promote,
    Dismiss { reason: String },
}

impl MemoryCandidateDecisionKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Promote => "promote",
            Self::Dismiss { .. } => "dismiss",
        }
    }

    pub fn is_promote(&self) -> bool {
        matches!(self, Self::Promote)
    }

    pub fn validate(&self) -> Result<(), MemoryWiringContractError> {
        match self {
            Self::Promote => Ok(()),
            Self::Dismiss { reason } => {
                if reason.trim().is_empty()
                    || reason.contains('\0')
                    || reason.len() > MAX_DISMISSAL_REASON_BYTES
                {
                    return Err(MemoryWiringContractError::InvalidField {
                        field: "decision.reason",
                        message: format!(
                            "a dismissal reason must be nonblank, NUL-free, and at most {MAX_DISMISSAL_REASON_BYTES} bytes"
                        ),
                    });
                }
                Ok(())
            }
        }
    }
}

/// Client-composed request to decide one candidate.
///
/// `deny_unknown_fields` plus the deliberate absence of an authentication field
/// means a payload that tries to assert its own provenance is refused at the
/// boundary rather than silently ignored (ADR-0018's rule, restated for this
/// mutation family).
///
/// `expected_ledger_revision` is a compare-and-swap against the candidate
/// ledger's revision, and `request_id` keys the idempotency receipt — the same
/// discipline governed-task mutations use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryCandidateDecisionInput {
    pub request_id: GovernedRequestId,
    pub project_id: String,
    pub candidate_id: MemoryCandidateId,
    pub decision: MemoryCandidateDecisionKind,
    pub actor: GovernedActor,
    pub expected_ledger_revision: u64,
}

impl MemoryCandidateDecisionInput {
    pub fn validate(&self) -> Result<(), MemoryWiringContractError> {
        if self.project_id.trim().is_empty() {
            return Err(MemoryWiringContractError::InvalidField {
                field: "project_id",
                message: "must be nonblank".to_string(),
            });
        }
        if self.actor.id.trim().is_empty() {
            return Err(MemoryWiringContractError::InvalidField {
                field: "actor.id",
                message: "must be nonblank".to_string(),
            });
        }
        self.decision.validate()
    }
}

/// The persisted decision record.
///
/// `authentication` is serde-defaulted to [`OperatorAuthentication::Declared`],
/// so a decision written by a direct-CLI or in-process caller (which has no
/// connection class at all) loads as declared rather than failing, exactly like
/// `OperatorDecision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryCandidateDecision {
    pub request_id: GovernedRequestId,
    pub candidate_id: MemoryCandidateId,
    pub decision: MemoryCandidateDecisionKind,
    pub actor: GovernedActor,
    /// Daemon-stamped connection provenance. Never read from client payload.
    #[serde(default)]
    pub authentication: OperatorAuthentication,
    pub decided_at: String,
    pub based_on_ledger_revision: u64,
    pub resulting_ledger_revision: u64,
    /// Present only for a promotion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_id: Option<MemoryRecordId>,
}

/// Everything a caller needs after a decision lands.
///
/// `replayed` distinguishes a fresh decision from an idempotent replay so an
/// operator surface can say "already decided" instead of implying it just
/// happened. `retrieval_index_dirty` reports whether this decision left the
/// retrieval index needing a reindex — true only for a promotion, because a
/// pending or dismissed candidate is never indexed (ADR-0013 rule 9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryCandidateDecisionOutcome {
    pub decision: MemoryCandidateDecision,
    pub candidate: AcceptedRunMemoryCandidate,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<MemoryRecord>,
    pub replayed: bool,
    pub projection_digest: String,
    pub retrieval_index_dirty: bool,
}

/// Daemon request. The handler belongs to the daemon lane; this type exists so
/// that lane never has to edit a file this one owns.
///
/// Authorization contract for whoever wires it: this mutation is operator-class
/// only. It must be gated the same way `RecordOperatorDecision` is — refused on
/// a connection that has not presented this daemon run's operator capability —
/// and the resulting [`OperatorAuthentication`] stamped from the connection,
/// never from the payload. A refusal must leave the candidate ledger, the
/// memory log, and the projection byte-identical.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecideMemoryCandidateRequest {
    pub decision: MemoryCandidateDecisionInput,
}

/// Daemon acknowledgement.
///
/// `indexed_records` and `index_error` report the daemon's follow-up reindex
/// after a promotion (the decision itself never opens SQLite inside the ledger
/// lock, ADR-0020 rule 18). Both are absent for a dismissal or a replay, and
/// serde-defaulted so an ack from a daemon that did not reindex still loads.
/// A failed reindex never undoes the decision: the marker stays dirty and the
/// next promotion, or `impulse-rs memory-review reindex`, catches up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecideMemoryCandidateAck {
    pub outcome: MemoryCandidateDecisionOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indexed_records: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_error: Option<String>,
}

/// Daemon request: read the accepted-run review queue.
///
/// Read-only and not operator-gated: the same candidates already reach every
/// connection through the workbench snapshot. What this adds is the ledger
/// `revision` a decision must name as `expected_ledger_revision`, read under
/// the same lock as the candidates so the pair is consistent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListMemoryCandidatesRequest {
    pub project_id: String,
}

/// The review queue as one consistent read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryCandidateReviewSnapshot {
    pub project_id: String,
    /// Compare-and-swap value for the next decision.
    pub ledger_revision: u64,
    /// Every candidate for the project, pending and decided, newest first.
    pub candidates: Vec<AcceptedRunMemoryCandidate>,
    /// Committed promoted records currently in the projection.
    pub promoted_record_count: usize,
    /// Whether the retrieval index is behind the projection.
    pub retrieval_index_dirty: bool,
}

impl MemoryCandidateReviewSnapshot {
    /// Candidates still awaiting an operator decision.
    pub fn pending(&self) -> impl Iterator<Item = &AcceptedRunMemoryCandidate> {
        self.candidates
            .iter()
            .filter(|candidate| candidate.status.is_pending())
    }

    /// Resolve an operator-typed candidate reference: the full id, or a unique
    /// prefix of the hex after `memory-candidate-` (at least 8 characters),
    /// the way a short Git hash names a commit.
    pub fn resolve_candidate(
        &self,
        reference: &str,
    ) -> Result<&AcceptedRunMemoryCandidate, MemoryWiringContractError> {
        const PREFIX: &str = "memory-candidate-";
        const MIN_SHORT_ID: usize = 8;
        let reference = reference.trim();
        if let Some(exact) = self
            .candidates
            .iter()
            .find(|candidate| candidate.id.as_str() == reference)
        {
            return Ok(exact);
        }
        let short = reference.strip_prefix(PREFIX).unwrap_or(reference);
        if short.len() < MIN_SHORT_ID || !short.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(MemoryWiringContractError::InvalidField {
                field: "candidate_id",
                message: format!(
                    "`{reference}` is not a candidate id or a hex prefix of at least \
                     {MIN_SHORT_ID} characters"
                ),
            });
        }
        let mut matches = self.candidates.iter().filter(|candidate| {
            candidate
                .id
                .as_str()
                .strip_prefix(PREFIX)
                .is_some_and(|hex| hex.starts_with(short))
        });
        match (matches.next(), matches.next()) {
            (Some(only), None) => Ok(only),
            (None, _) => Err(MemoryWiringContractError::InvalidField {
                field: "candidate_id",
                message: format!(
                    "no candidate in project `{}` matches `{reference}`",
                    self.project_id
                ),
            }),
            (Some(_), Some(_)) => Err(MemoryWiringContractError::InvalidField {
                field: "candidate_id",
                message: format!(
                    "`{reference}` matches more than one candidate; use more characters"
                ),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::governed_task::GovernedActorKind;

    fn actor() -> GovernedActor {
        GovernedActor {
            kind: GovernedActorKind::Operator,
            id: "operator-a".to_string(),
        }
    }

    fn input(decision: MemoryCandidateDecisionKind) -> MemoryCandidateDecisionInput {
        MemoryCandidateDecisionInput {
            request_id: GovernedRequestId::try_new("request-a").unwrap(),
            project_id: "project-a".to_string(),
            candidate_id: MemoryCandidateId::try_new(format!(
                "memory-candidate-{}",
                "a".repeat(64)
            ))
            .unwrap(),
            decision,
            actor: actor(),
            expected_ledger_revision: 3,
        }
    }

    #[test]
    fn test_decision_input_round_trips_through_serde() {
        for decision in [
            MemoryCandidateDecisionKind::Promote,
            MemoryCandidateDecisionKind::Dismiss {
                reason: "duplicates an existing record".to_string(),
            },
        ] {
            let original = input(decision);
            let json = serde_json::to_string(&original).unwrap();
            let decoded: MemoryCandidateDecisionInput = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, original);
        }
    }

    #[test]
    fn test_decision_input_rejects_a_client_asserted_authentication_field() {
        let json = serde_json::to_value(input(MemoryCandidateDecisionKind::Promote)).unwrap();
        let mut object = json.as_object().unwrap().clone();
        assert!(
            !object.contains_key("authentication"),
            "the input contract must not carry an authentication field"
        );
        object.insert(
            "authentication".to_string(),
            serde_json::json!("capability_authenticated"),
        );
        let error = serde_json::from_value::<MemoryCandidateDecisionInput>(
            serde_json::Value::Object(object),
        )
        .unwrap_err();
        assert!(format!("{error}").contains("authentication"));
    }

    #[test]
    fn test_decision_validate_blank_dismissal_reason_returns_error() {
        for reason in ["", "   ", "\n\t "] {
            let error = input(MemoryCandidateDecisionKind::Dismiss {
                reason: reason.to_string(),
            })
            .validate()
            .unwrap_err();
            assert!(format!("{error}").contains("decision.reason"));
        }
    }

    #[test]
    fn test_decision_validate_oversized_dismissal_reason_returns_error() {
        let error = input(MemoryCandidateDecisionKind::Dismiss {
            reason: "x".repeat(MAX_DISMISSAL_REASON_BYTES + 1),
        })
        .validate()
        .unwrap_err();
        assert!(format!("{error}").contains("decision.reason"));
    }

    #[test]
    fn test_decision_validate_blank_project_or_actor_returns_error() {
        let mut blank_project = input(MemoryCandidateDecisionKind::Promote);
        blank_project.project_id = "  ".to_string();
        assert!(format!("{}", blank_project.validate().unwrap_err()).contains("project_id"));

        let mut blank_actor = input(MemoryCandidateDecisionKind::Promote);
        blank_actor.actor.id = "  ".to_string();
        assert!(format!("{}", blank_actor.validate().unwrap_err()).contains("actor.id"));
    }

    #[test]
    fn test_decision_kind_labels_are_stable() {
        assert_eq!(MemoryCandidateDecisionKind::Promote.label(), "promote");
        assert!(MemoryCandidateDecisionKind::Promote.is_promote());
        let dismiss = MemoryCandidateDecisionKind::Dismiss {
            reason: "stale".to_string(),
        };
        assert_eq!(dismiss.label(), "dismiss");
        assert!(!dismiss.is_promote());
    }

    #[test]
    fn test_persisted_decision_without_authentication_loads_as_declared() {
        let json = serde_json::json!({
            "request_id": "request-a",
            "candidate_id": format!("memory-candidate-{}", "a".repeat(64)),
            "decision": { "kind": "promote" },
            "actor": { "kind": "operator", "id": "operator-a" },
            "decided_at": "2026-09-12T10:00:00Z",
            "based_on_ledger_revision": 3,
            "resulting_ledger_revision": 4
        });
        let decoded: MemoryCandidateDecision = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.authentication, OperatorAuthentication::Declared);
        assert!(decoded.record_id.is_none());

        let round_trip: MemoryCandidateDecision =
            serde_json::from_str(&serde_json::to_string(&decoded).unwrap()).unwrap();
        assert_eq!(round_trip, decoded);
    }

    #[test]
    fn test_request_and_ack_round_trip() {
        let request = DecideMemoryCandidateRequest {
            decision: input(MemoryCandidateDecisionKind::Promote),
        };
        let decoded: DecideMemoryCandidateRequest =
            serde_json::from_str(&serde_json::to_string(&request).unwrap()).unwrap();
        assert_eq!(decoded, request);
    }

    fn promoted_decision() -> MemoryCandidateDecision {
        let record = crate::memory_candidate::tests::record('a');
        MemoryCandidateDecision {
            request_id: GovernedRequestId::try_new("request-a").unwrap(),
            candidate_id: crate::memory_candidate::tests::candidate().id,
            decision: MemoryCandidateDecisionKind::Promote,
            actor: actor(),
            authentication: OperatorAuthentication::CapabilityAuthenticated,
            decided_at: "2026-09-12T10:00:00Z".to_string(),
            based_on_ledger_revision: 3,
            resulting_ledger_revision: 4,
            record_id: Some(record.id),
        }
    }

    #[test]
    fn test_decision_kind_wire_tags() {
        assert_eq!(
            serde_json::to_value(MemoryCandidateDecisionKind::Promote).unwrap(),
            serde_json::json!({"kind": "promote"})
        );
        let dismiss = MemoryCandidateDecisionKind::Dismiss {
            reason: "stale".to_string(),
        };
        let json = serde_json::to_value(&dismiss).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"kind": "dismiss", "data": {"reason": "stale"}})
        );
        assert_eq!(json["kind"], dismiss.label());
        assert_eq!(
            serde_json::from_value::<MemoryCandidateDecisionKind>(json).unwrap(),
            dismiss
        );
        // A dismissal without its reason is not representable on the wire.
        assert!(serde_json::from_value::<MemoryCandidateDecisionKind>(
            serde_json::json!({"kind": "dismiss", "data": {}})
        )
        .is_err());
    }

    #[test]
    fn test_authenticated_promotion_decision_round_trips_with_its_record_id() {
        let decision = promoted_decision();
        let json = serde_json::to_value(&decision).unwrap();
        assert_eq!(json["authentication"], "capability_authenticated");
        assert!(json["record_id"].is_string());
        assert_eq!(
            serde_json::from_value::<MemoryCandidateDecision>(json).unwrap(),
            decision
        );
    }

    #[test]
    fn test_outcome_and_ack_round_trip_and_record_is_optional() {
        let outcome = MemoryCandidateDecisionOutcome {
            decision: promoted_decision(),
            candidate: crate::memory_candidate::tests::candidate(),
            record: Some(crate::memory_candidate::tests::record('a')),
            replayed: true,
            projection_digest: format!("sha256:{}", "e".repeat(64)),
            retrieval_index_dirty: true,
        };
        let ack = DecideMemoryCandidateAck {
            outcome,
            indexed_records: Some(1),
            index_error: None,
        };
        let decoded: DecideMemoryCandidateAck =
            serde_json::from_str(&serde_json::to_string(&ack).unwrap()).unwrap();
        assert_eq!(decoded, ack);

        // An ack from a daemon that did not reindex still loads.
        let mut bare = serde_json::to_value(&ack).unwrap();
        bare.as_object_mut().unwrap().remove("indexed_records");
        let bare: DecideMemoryCandidateAck = serde_json::from_value(bare).unwrap();
        assert_eq!(bare.indexed_records, None);
        assert_eq!(bare.index_error, None);

        let mut dismissed = ack.outcome;
        dismissed.record = None;
        let json = serde_json::to_value(&dismissed).unwrap();
        assert!(json.get("record").is_none());
        assert_eq!(
            serde_json::from_value::<MemoryCandidateDecisionOutcome>(json).unwrap(),
            dismissed
        );
    }

    #[test]
    fn test_request_rejects_unknown_fields_at_the_envelope() {
        let mut json = serde_json::to_value(DecideMemoryCandidateRequest {
            decision: input(MemoryCandidateDecisionKind::Promote),
        })
        .unwrap();
        json.as_object_mut()
            .unwrap()
            .insert("authentication".to_string(), serde_json::json!("declared"));
        assert!(serde_json::from_value::<DecideMemoryCandidateRequest>(json).is_err());
    }

    fn snapshot_with(ids: &[&str]) -> MemoryCandidateReviewSnapshot {
        let candidates = ids
            .iter()
            .map(|hex| {
                let mut candidate = crate::memory_candidate::tests::candidate();
                candidate.id =
                    MemoryCandidateId::try_new(format!("memory-candidate-{hex}")).unwrap();
                candidate
            })
            .collect();
        MemoryCandidateReviewSnapshot {
            project_id: "project-a".to_string(),
            ledger_revision: 2,
            candidates,
            promoted_record_count: 0,
            retrieval_index_dirty: false,
        }
    }

    #[test]
    fn test_review_snapshot_and_list_request_round_trip_through_serde() {
        let snapshot = snapshot_with(&[&"a".repeat(64)]);
        let decoded: MemoryCandidateReviewSnapshot =
            serde_json::from_str(&serde_json::to_string(&snapshot).unwrap()).unwrap();
        assert_eq!(decoded, snapshot);
        assert_eq!(decoded.pending().count(), 1);

        let request = ListMemoryCandidatesRequest {
            project_id: "project-a".to_string(),
        };
        let decoded: ListMemoryCandidatesRequest =
            serde_json::from_str(&serde_json::to_string(&request).unwrap()).unwrap();
        assert_eq!(decoded, request);
        assert!(serde_json::from_value::<ListMemoryCandidatesRequest>(
            serde_json::json!({"project_id": "project-a", "extra": 1})
        )
        .is_err());
    }

    #[test]
    fn test_resolve_candidate_accepts_full_id_and_unique_prefix() {
        let first = format!("1234abcd{}", "0".repeat(56));
        let second = format!("1234abce{}", "0".repeat(56));
        let snapshot = snapshot_with(&[&first, &second]);

        let full = format!("memory-candidate-{first}");
        assert_eq!(snapshot.resolve_candidate(&full).unwrap().id.as_str(), full);
        assert_eq!(
            snapshot.resolve_candidate("1234abce").unwrap().id.as_str(),
            format!("memory-candidate-{second}")
        );
        assert_eq!(
            snapshot
                .resolve_candidate("memory-candidate-1234abcd")
                .unwrap()
                .id
                .as_str(),
            full
        );
    }

    #[test]
    fn test_resolve_candidate_ambiguous_short_or_missing_is_refused() {
        let first = format!("1234abcd{}", "0".repeat(56));
        let second = format!("1234abce{}", "0".repeat(56));
        let snapshot = snapshot_with(&[&first, &second]);

        let ambiguous = snapshot.resolve_candidate("1234abc").unwrap_err();
        assert!(ambiguous.to_string().contains("at least 8"));
        let ambiguous = format!(
            "{}",
            snapshot.resolve_candidate(&"1234ab".repeat(2)).unwrap_err()
        );
        assert!(ambiguous.contains("no candidate"), "{ambiguous}");
        let shared = snapshot_with(&[&first, &format!("1234abcd{}", "1".repeat(56))]);
        let error = shared
            .resolve_candidate("1234abcd")
            .unwrap_err()
            .to_string();
        assert!(error.contains("more than one"), "{error}");
        assert!(snapshot.resolve_candidate("not-hex!").is_err());
    }
}
