//! `impulse-rs memory-review` — the operator's surface for the ADR-0020
//! accepted-run memory review queue.
//!
//! `list` reads the queue directly from project state or through the daemon.
//! `promote` and `dismiss` always go through the daemon: it is the single
//! writer of the ledger and the one place a decision can be stamped
//! capability-authenticated from the connection it arrived on.

use anyhow::{Context, Result};
use impulse_ops::governed_task::{GovernedActor, GovernedActorKind, GovernedRequestId};
use impulse_ops::memory_candidate::{AcceptedRunMemoryCandidate, MemoryCandidateStatus};
use impulse_ops::memory_wiring::{
    DecideMemoryCandidateAck, MemoryCandidateDecisionInput, MemoryCandidateDecisionKind,
    MemoryCandidateReviewSnapshot,
};

use crate::cli::MemoryReviewCommands;
use crate::client::DaemonClient;
use crate::state::SharedState;

use super::print_json;

/// Characters of the candidate hash shown in text output. Long enough to stay
/// unique in any realistic queue, and accepted back by `promote`/`dismiss`.
const SHORT_ID_CHARS: usize = 12;
const SUMMARY_PREVIEW_CHARS: usize = 110;

pub(crate) const DECISIONS_NEED_DAEMON: &str =
    "memory-review promote and dismiss require --daemon: the project daemon is the single writer \
     of the review ledger and stamps the decision from your operator connection";

/// Project id for the review queue: explicit, then `IMPULSE_PROJECT_ID`, then
/// the current directory's name sanitized the way the daemon derives it. A
/// wrong guess is refused by the daemon with the id it expected.
pub(crate) fn review_project_id(explicit: Option<String>) -> Result<String> {
    if let Some(project_id) = explicit
        .or_else(|| std::env::var("IMPULSE_PROJECT_ID").ok())
        .filter(|value| !value.trim().is_empty())
    {
        return Ok(project_id);
    }
    let cwd = std::env::current_dir().context("Failed to read the current directory")?;
    let cwd = cwd.canonicalize().unwrap_or(cwd);
    let name = cwd
        .file_name()
        .map(|segment| segment.to_string_lossy().to_string())
        .unwrap_or_else(|| "impulse-project".to_string());
    Ok(impulse_ops::sanitize_id(&name))
}

fn short_id(candidate: &AcceptedRunMemoryCandidate) -> &str {
    let hex = candidate
        .id
        .as_str()
        .strip_prefix("memory-candidate-")
        .unwrap_or(candidate.id.as_str());
    hex.get(..SHORT_ID_CHARS).unwrap_or(hex)
}

fn preview(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= SUMMARY_PREVIEW_CHARS {
        return flat;
    }
    let cut: String = flat.chars().take(SUMMARY_PREVIEW_CHARS - 1).collect();
    format!("{cut}…")
}

fn status_word(status: &MemoryCandidateStatus) -> &'static str {
    match status {
        MemoryCandidateStatus::PendingReview => "pending",
        MemoryCandidateStatus::Promoted { .. } => "promoted",
        MemoryCandidateStatus::Dismissed { .. } => "dismissed",
    }
}

/// The queue as an operator reads it. Pending candidates first, newest first
/// within each group; decided ones only with `all`.
pub(crate) fn format_review_queue(snapshot: &MemoryCandidateReviewSnapshot, all: bool) -> String {
    let pending = snapshot.pending().count();
    let mut out = format!(
        "Memory review for {} (ledger revision {})\n",
        snapshot.project_id, snapshot.ledger_revision
    );
    let mut shown = snapshot
        .candidates
        .iter()
        .filter(|candidate| all || candidate.status.is_pending())
        .collect::<Vec<_>>();
    // Stable sort keeps the snapshot's newest-first order within each group.
    shown.sort_by_key(|candidate| !candidate.status.is_pending());
    if shown.is_empty() {
        out.push_str("  nothing waiting for review\n");
    }
    for candidate in shown {
        out.push_str(&format!(
            "  {:<9} {}  {}  (runtime {}, staged {})\n",
            status_word(&candidate.status),
            short_id(candidate),
            preview(&candidate.task),
            candidate.runtime_id,
            candidate.staged_at,
        ));
        out.push_str(&format!(
            "            {}\n",
            preview(&candidate.proposed_summary)
        ));
        if let MemoryCandidateStatus::Dismissed { reason, .. } = &candidate.status {
            out.push_str(&format!("            dismissed: {}\n", preview(reason)));
        }
    }
    out.push_str(&format!(
        "{pending} pending, {} promoted record(s), retrieval index {}\n",
        snapshot.promoted_record_count,
        if snapshot.retrieval_index_dirty {
            "needs reindex"
        } else {
            "up to date"
        }
    ));
    if pending > 0 {
        out.push_str(
            "Decide with `impulse-rs --daemon memory-review promote <id>` or \
             `... dismiss <id> --reason \"...\"`.\n",
        );
    }
    out
}

pub(crate) fn format_decision_ack(ack: &DecideMemoryCandidateAck) -> String {
    let outcome = &ack.outcome;
    let verb = if outcome.candidate.status.is_promoted() {
        "Promoted"
    } else {
        "Dismissed"
    };
    let mut out = format!(
        "{verb} {} ({}){}\n",
        short_id(&outcome.candidate),
        preview(&outcome.candidate.task),
        if outcome.replayed {
            ", already recorded"
        } else {
            ""
        }
    );
    out.push_str(&format!(
        "  ledger revision {}, authentication {:?}\n",
        outcome.decision.resulting_ledger_revision, outcome.decision.authentication
    ));
    if let Some(record) = &outcome.record {
        out.push_str(&format!("  memory record {}\n", record.id));
    }
    match (&ack.indexed_records, &ack.index_error) {
        (Some(count), _) => out.push_str(&format!(
            "  reindexed {count} promoted record(s); memory_search can find it now\n"
        )),
        (None, Some(error)) => out.push_str(&format!(
            "  reindex failed, the index stays marked dirty and the next promotion retries: {error}\n"
        )),
        (None, None) => {}
    }
    out
}

/// `memory-review list` without a daemon: read project state directly.
pub(crate) fn handle_list_direct(
    state: &SharedState,
    project_id: Option<String>,
    all: bool,
    json: bool,
) -> Result<()> {
    let project_id = match project_id {
        Some(project_id) => project_id,
        // In direct mode the state itself knows its project id, so there is
        // nothing to guess.
        None => state.governed_project_id(),
    };
    let snapshot = state.memory_candidate_review_snapshot(&project_id)?;
    if json {
        return print_json(&snapshot);
    }
    print!("{}", format_review_queue(&snapshot, all));
    Ok(())
}

/// `memory-review …` through the daemon.
pub(crate) async fn handle_daemon(
    client: &DaemonClient,
    action: MemoryReviewCommands,
) -> Result<()> {
    match action {
        MemoryReviewCommands::List {
            project_id,
            all,
            json,
        } => {
            let snapshot = client
                .list_memory_candidates(review_project_id(project_id)?)
                .await?;
            if json {
                return print_json(&snapshot);
            }
            print!("{}", format_review_queue(&snapshot, all));
            Ok(())
        }
        MemoryReviewCommands::Promote {
            candidate,
            project_id,
            actor,
            json,
        } => {
            decide(
                client,
                project_id,
                &candidate,
                actor,
                MemoryCandidateDecisionKind::Promote,
                json,
            )
            .await
        }
        MemoryReviewCommands::Dismiss {
            candidate,
            reason,
            project_id,
            actor,
            json,
        } => {
            decide(
                client,
                project_id,
                &candidate,
                actor,
                MemoryCandidateDecisionKind::Dismiss { reason },
                json,
            )
            .await
        }
    }
}

async fn decide(
    client: &DaemonClient,
    project_id: Option<String>,
    candidate: &str,
    actor: String,
    decision: MemoryCandidateDecisionKind,
    json: bool,
) -> Result<()> {
    // Resolve the id and read the revision in one consistent snapshot, so the
    // decision names exactly the ledger state the operator was shown.
    let snapshot = client
        .list_memory_candidates(review_project_id(project_id)?)
        .await?;
    let target = snapshot.resolve_candidate(candidate)?;
    let input = MemoryCandidateDecisionInput {
        request_id: GovernedRequestId::try_new(format!("memory-review-{}", uuid::Uuid::new_v4()))
            .context("generated memory review request id was invalid")?,
        project_id: snapshot.project_id.clone(),
        candidate_id: target.id.clone(),
        decision,
        actor: GovernedActor {
            kind: GovernedActorKind::Operator,
            id: actor,
        },
        expected_ledger_revision: snapshot.ledger_revision,
    };
    input.validate().context("Invalid memory review decision")?;
    let ack = client.decide_memory_candidate(input).await?;
    if json {
        return print_json(&ack);
    }
    print!("{}", format_decision_ack(&ack));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use impulse_ops::memory_candidate::MemoryCandidateId;

    fn snapshot() -> MemoryCandidateReviewSnapshot {
        let json = serde_json::json!({
            "project_id": "demo",
            "ledger_revision": 3,
            "candidates": [],
            "promoted_record_count": 2,
            "retrieval_index_dirty": true,
        });
        serde_json::from_value(json).unwrap()
    }

    fn candidate(hex_char: char, status: MemoryCandidateStatus) -> AcceptedRunMemoryCandidate {
        let (_root, state) = crate::state::test_support::state();
        let task = crate::state::test_support::accept_run(&state, "fixture");
        let mut candidate = state
            .memory_candidate_review_snapshot(&task.project_id)
            .unwrap()
            .candidates
            .remove(0);
        candidate.id = MemoryCandidateId::try_new(format!(
            "memory-candidate-{}",
            hex_char.to_string().repeat(64)
        ))
        .unwrap();
        candidate.status = status;
        candidate
    }

    #[test]
    fn test_format_review_queue_empty_says_nothing_waiting() {
        let text = format_review_queue(&snapshot(), false);
        assert!(text.contains("demo (ledger revision 3)"));
        assert!(text.contains("nothing waiting for review"));
        assert!(text.contains("0 pending, 2 promoted record(s), retrieval index needs reindex"));
        assert!(!text.contains("Decide with"));
    }

    #[test]
    fn test_format_review_queue_hides_decided_unless_all() {
        let mut snapshot = snapshot();
        snapshot.candidates = vec![
            candidate(
                'b',
                MemoryCandidateStatus::Dismissed {
                    reason: "duplicate of an ADR".to_string(),
                    decided_at: "2026-12-01T00:00:00Z".to_string(),
                    decided_by: GovernedActor {
                        kind: GovernedActorKind::Operator,
                        id: "operator".to_string(),
                    },
                },
            ),
            candidate('a', MemoryCandidateStatus::PendingReview),
        ];

        let pending_only = format_review_queue(&snapshot, false);
        assert!(pending_only.contains(&format!("pending   {}", "a".repeat(SHORT_ID_CHARS))));
        assert!(!pending_only.contains("dismissed"));
        assert!(pending_only.contains("Decide with"));

        let everything = format_review_queue(&snapshot, true);
        let pending_at = everything.find("pending   ").unwrap();
        let dismissed_at = everything.find("dismissed ").unwrap();
        assert!(pending_at < dismissed_at, "pending candidates come first");
        assert!(everything.contains("dismissed: duplicate of an ADR"));
    }

    #[test]
    fn test_preview_flattens_and_truncates_long_text() {
        let long = format!("line one\n\n{}", "word ".repeat(60));
        let shown = preview(&long);
        assert!(!shown.contains('\n'));
        assert_eq!(shown.chars().count(), SUMMARY_PREVIEW_CHARS);
        assert!(shown.ends_with('…'));
        assert_eq!(preview("short"), "short");
    }

    #[test]
    fn test_review_project_id_prefers_explicit_value() {
        assert_eq!(
            review_project_id(Some("explicit-project".to_string())).unwrap(),
            "explicit-project"
        );
    }
}
