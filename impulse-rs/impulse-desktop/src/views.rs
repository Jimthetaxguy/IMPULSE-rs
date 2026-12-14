//! Center-stage views for the Dioxus desktop shell.
//!
//! The shell renders one of these in the `terminal-stage` column based on the
//! active left-rail selection. The Terminal view (brand hero + xterm mounts)
//! lives in `ui.rs` and is kept alive across switches so the terminal interop
//! is never torn down; every other view lives here and binds directly to the
//! `ProjectOpsSnapshot` DTOs.
//!
//! Design contract: `docs/design/2026-06-13-anthropic-2a4KuevwMQ3tBaBgQ-Mi_w`.
//! - One focal point per view (P01): each view opens with a single hero band.
//! - Quiet by default, loud on signal (P04): data renders in calm cyan; only
//!   the Review "apply" affordance and critical interventions earn warm accent.
//! - Bloom is reserved for the brand lockup, never data screens (P05).
//!
//! Invariant: the non-Terminal views (Memory/Review/Artifacts/Supervisor) are
//! mounted only while selected (see the `match active` in `ui.rs`), so each
//! hardcodes the `active` CSS class — correct as long as that mount-when-active
//! contract holds. Only the Terminal view is kept alive across switches.

use dioxus::prelude::*;
use impulse_ops::memory_candidate::{
    AcceptedRunMemoryCandidate, AcceptedRunSourceAssurance, MemoryCandidateStatus,
};
use impulse_ops::{
    ArtifactEnvelope, ArtifactStatus, ArtifactViewHint, ContextHealthSummary, InsightRecord,
    MemorySummary, RetrievalSummary,
};

use crate::memory_review::{dismissal_reason_is_valid, MemoryCandidateDecisionUiRequest};
use crate::theme::{artifact_status_class, artifact_status_label, format_count, usage_meter_pct};

/// The five center-stage destinations reachable from the left-rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopView {
    Terminal,
    Memory,
    Review,
    Artifacts,
    Supervisor,
}

impl DesktopView {
    /// Rail order; also drives `ViewRail` iteration in `ui.rs`.
    pub const ALL: [DesktopView; 5] = [
        DesktopView::Terminal,
        DesktopView::Memory,
        DesktopView::Review,
        DesktopView::Artifacts,
        DesktopView::Supervisor,
    ];

    /// Human label shown on the rail button.
    pub fn label(self) -> &'static str {
        match self {
            DesktopView::Terminal => "Terminal",
            DesktopView::Memory => "Memory",
            DesktopView::Review => "Review",
            DesktopView::Artifacts => "Artifacts",
            DesktopView::Supervisor => "Supervisor",
        }
    }

    /// Stable slug used for `data-view` attributes and CSS hooks.
    pub fn slug(self) -> &'static str {
        match self {
            DesktopView::Terminal => "terminal",
            DesktopView::Memory => "memory",
            DesktopView::Review => "review",
            DesktopView::Artifacts => "artifacts",
            DesktopView::Supervisor => "supervisor",
        }
    }
}

/// A user intent emitted by an artifact action button. The shell records the
/// latest intent in its status line; wiring it to a real host command is a
/// deliberate follow-up (the command surface stays untouched here).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellIntent {
    ArtifactAction { artifact_id: String, action: String },
}

impl ShellIntent {
    /// One-line description shown in the shell's status line.
    pub fn describe(&self) -> String {
        match self {
            ShellIntent::ArtifactAction {
                artifact_id,
                action,
            } => format!("{action} on artifact {artifact_id}"),
        }
    }
}

fn view_hint_label(hint: &ArtifactViewHint) -> &'static str {
    match hint {
        ArtifactViewHint::SummaryCard => "summary",
        ArtifactViewHint::Table => "table",
        ArtifactViewHint::Timeline => "timeline",
        ArtifactViewHint::Diff => "diff",
        ArtifactViewHint::Log => "log",
        ArtifactViewHint::Markdown => "markdown",
        ArtifactViewHint::RawJson => "json",
    }
}

/// Ordering used when grouping artifacts: the things needing attention first.
const ARTIFACT_STATUS_ORDER: [ArtifactStatus; 5] = [
    ArtifactStatus::Pending,
    ArtifactStatus::Staged,
    ArtifactStatus::Ready,
    ArtifactStatus::Applied,
    ArtifactStatus::Acknowledged,
];

// ──────────────────────────── Shared primitives ────────────────────────────

#[component]
fn MeterBar(pct: i32, tone: String) -> Element {
    rsx! {
        div { class: "meter-bar",
            div { class: "meter-fill tone-{tone}", style: "width:{pct}%;" }
        }
    }
}

#[component]
fn StatCard(label: String, value: String, sub: String) -> Element {
    rsx! {
        div { class: "view-card",
            div { class: "view-card-k", "{label}" }
            div { class: "view-card-v", "{value}" }
            div { class: "view-card-s", "{sub}" }
        }
    }
}

#[component]
fn InsightStream(insights: Vec<InsightRecord>, empty_note: String) -> Element {
    rsx! {
        section { class: "view-section insight-stream", "data-source": "recent_insights",
            h3 { "Recent insights" }
            if insights.is_empty() {
                p { class: "section-empty", "{empty_note}" }
            } else {
                div { class: "insight-list",
                    for (i, insight) in insights.iter().enumerate() {
                        {
                            let when = insight
                                .timestamp
                                .clone()
                                .unwrap_or_else(|| "—".to_string());
                            let kind = if insight.kind.is_empty() {
                                "note"
                            } else {
                                insight.kind.as_str()
                            };
                            rsx! {
                                div { key: "{i}", class: "insight-row",
                                    span { class: "insight-when", "{when}" }
                                    span { class: "insight-kind", "{kind}" }
                                    span { class: "insight-agent", "{insight.agent_label}" }
                                    span { class: "insight-content", "{insight.content}" }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

// ──────────────────────────── Memory view ────────────────────────────

/// Context-health hero + genome/session cards + retrieval status + insight
/// stream. Calm cyan throughout — this is the everyday "what does my AI
/// remember" surface, never a bloom screen.
#[component]
pub fn MemoryView(
    context: ContextHealthSummary,
    memory: MemorySummary,
    retrieval: RetrievalSummary,
    memory_candidates: Vec<AcceptedRunMemoryCandidate>,
    on_decide: EventHandler<MemoryCandidateDecisionUiRequest>,
) -> Element {
    let pending_candidates = memory_candidates
        .iter()
        .filter(|candidate| candidate.status.is_pending())
        .count();
    let pct = usage_meter_pct(context.usage_fraction);
    let tier = if context.tier.is_empty() {
        "idle"
    } else {
        context.tier.as_str()
    };
    let tokens = format_count(context.estimated_tokens);
    let window = format_count(context.window_tokens);
    let last_genome = memory
        .last_genome_update
        .clone()
        .unwrap_or_else(|| "never".to_string());
    let vector = if retrieval.vector_enabled {
        "on"
    } else {
        "off"
    };
    let strategy = if retrieval.semantic_strategy.is_empty() {
        "—"
    } else {
        retrieval.semantic_strategy.as_str()
    };
    let mode = if retrieval.mode.is_empty() {
        "—"
    } else {
        retrieval.mode.as_str()
    };
    let backend = if retrieval.backend.is_empty() {
        "—"
    } else {
        retrieval.backend.as_str()
    };

    rsx! {
        div { class: "stage-view view-memory active", "data-view": "memory",
            header { class: "view-hero",
                div { class: "view-eyebrow", "Context health" }
                div { class: "view-hero-row",
                    div { class: "view-hero-value", "{pct}%" }
                    div { class: "view-hero-meta",
                        div { class: "view-hero-tier", "tier · {tier}" }
                        div { class: "view-hero-sub", "{tokens} of {window} tokens" }
                    }
                }
                MeterBar { pct, tone: "cyan".to_string() }
            }
            div { class: "card-grid",
                StatCard {
                    label: "Genome".to_string(),
                    value: memory.genome_decisions.to_string(),
                    sub: format!("decisions · last {last_genome}"),
                }
                StatCard {
                    label: "Sessions".to_string(),
                    value: memory.active_sessions.to_string(),
                    sub: "active".to_string(),
                }
                StatCard {
                    label: "History".to_string(),
                    value: memory.history_entries.to_string(),
                    sub: "entries".to_string(),
                }
                StatCard {
                    label: "Injections".to_string(),
                    value: context.injection_count.to_string(),
                    sub: format!("{} compactions", context.compaction_count),
                }
                StatCard {
                    label: "Candidates".to_string(),
                    value: pending_candidates.to_string(),
                    sub: format!("awaiting review · {} decided", memory_candidates.len() - pending_candidates),
                }
            }
            section { class: "view-section memory-candidates", "data-source": "memory_candidates",
                h3 { "Accepted-run candidates" }
                if memory_candidates.is_empty() {
                    p { class: "section-empty", "No accepted outcome is awaiting semantic-memory review." }
                } else {
                    div { class: "memory-candidate-list",
                        for candidate in memory_candidates {
                            {
                                let assurance = match candidate.source_assurance {
                                    AcceptedRunSourceAssurance::DaemonProfiledEvidenceDeclaredOperator =>
                                        "daemon-profiled evidence · declared operator",
                                    // ADR-0018: the approving connection presented this
                                    // daemon run's operator capability.
                                    AcceptedRunSourceAssurance::DaemonProfiledEvidenceAuthenticatedOperator =>
                                        "daemon-profiled evidence · authenticated operator",
                                    AcceptedRunSourceAssurance::CallerComposedEvidenceDeclaredOperator =>
                                        "caller-composed evidence · declared operator",
                                };
                                // ADR-0020: only a pending candidate offers
                                // Promote/Dismiss; a decision is terminal.
                                let status = match candidate.status {
                                    MemoryCandidateStatus::PendingReview => "Pending review — not stored in GENOME",
                                    MemoryCandidateStatus::Promoted { .. } => "Promoted — in the GENOME projection",
                                    MemoryCandidateStatus::Dismissed { .. } => "Dismissed — not stored in GENOME",
                                };
                                let review_candidate = candidate.clone();
                                rsx! {
                                    article {
                                        key: "{candidate.id}",
                                        class: "memory-candidate-card",
                                        "data-candidate-id": "{candidate.id}",
                                        div { class: "view-card-k", "{status}" }
                                        h4 { "{candidate.task}" }
                                        p { class: "memory-candidate-summary", "{candidate.proposed_summary}" }
                                        dl { class: "memory-candidate-evidence",
                                            dt { "Verified subject" }
                                            dd { code { "{candidate.subject_revision}" } }
                                            dt { "Verification" }
                                            dd { "{candidate.verification_policy}" }
                                            dt { "Assurance" }
                                            dd { "{assurance}" }
                                            dt { "Task / evidence" }
                                            dd {
                                                code { "{candidate.governed_task_id}" }
                                                " · "
                                                code { "{candidate.verification_id}" }
                                                " · "
                                                code { "{candidate.operator_decision_id}" }
                                            }
                                        }
                                        ul { class: "memory-candidate-criteria",
                                            for criterion in candidate.acceptance_criteria {
                                                li { "{criterion}" }
                                            }
                                        }
                                        if review_candidate.status.is_pending() {
                                            MemoryCandidateReviewActions {
                                                candidate: review_candidate,
                                                on_decide,
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            section { class: "view-section retrieval-status", "data-source": "retrieval",
                h3 { "Retrieval" }
                div { class: "kv-grid",
                    div { class: "kv", span { class: "kv-k", "backend" } span { class: "kv-v", "{backend}" } }
                    div { class: "kv", span { class: "kv-k", "mode" } span { class: "kv-v", "{mode}" } }
                    div { class: "kv", span { class: "kv-k", "vector" } span { class: "kv-v", "{vector}" } }
                    div { class: "kv", span { class: "kv-k", "strategy" } span { class: "kv-v", "{strategy}" } }
                }
            }
            InsightStream {
                insights: context.recent_insights.clone(),
                empty_note: "No insights captured yet this session.".to_string(),
            }
        }
    }
}

/// Promote / Dismiss for one pending candidate (ADR-0020).
///
/// Promote is one press: the candidate already passed verification and an
/// operator acceptance, and a promoted record can still be superseded later.
/// Dismiss asks for a reason first, because that reason is the only surviving
/// account of why an accepted outcome was kept out of project memory.
///
/// Neither press changes the card. It moves out of review when the daemon's
/// next ops snapshot says the decision landed.
#[component]
pub fn MemoryCandidateReviewActions(
    candidate: AcceptedRunMemoryCandidate,
    on_decide: EventHandler<MemoryCandidateDecisionUiRequest>,
) -> Element {
    let mut dismiss_armed = use_signal(|| false);
    let mut dismiss_draft = use_signal(String::new);
    let promote_candidate = candidate.clone();
    let dismiss_candidate = candidate.clone();
    let draft = dismiss_draft();
    let can_dismiss = dismissal_reason_is_valid(&draft);

    rsx! {
        div { class: "review-actions memory-candidate-actions",
            button {
                class: "invoke-button",
                "data-memory-control": "promote",
                onclick: move |_| {
                    if let Some(request) = MemoryCandidateDecisionUiRequest::promote(&promote_candidate) {
                        on_decide.call(request);
                    }
                },
                "Promote to project memory"
            }
            button {
                class: "invoke-button secondary",
                "data-memory-control": "dismiss",
                disabled: dismiss_armed(),
                onclick: move |_| dismiss_armed.set(true),
                "Dismiss"
            }
        }
        if dismiss_armed() {
            div {
                class: "memory-dismiss-confirmation",
                "data-memory-control": "dismiss-confirmation",
                role: "alertdialog",
                "aria-label": "Confirm memory candidate dismissal",
                strong { "Dismiss keeps this outcome out of project memory for good." }
                label { class: "workspace-field wide governed-rationale",
                    span { "Why this outcome should not be remembered" }
                    textarea {
                        placeholder: "State why this result is not worth keeping",
                        value: "{draft}",
                        oninput: move |event| dismiss_draft.set(event.value()),
                    }
                }
                div { class: "review-actions memory-candidate-actions",
                    button {
                        class: "invoke-button",
                        "data-memory-control": "dismiss-confirm",
                        disabled: !can_dismiss,
                        onclick: move |_| {
                            if let Some(request) =
                                MemoryCandidateDecisionUiRequest::dismiss(&dismiss_candidate, &dismiss_draft())
                            {
                                on_decide.call(request);
                                dismiss_armed.set(false);
                                dismiss_draft.set(String::new());
                            }
                        },
                        "Confirm dismissal"
                    }
                    button {
                        class: "invoke-button secondary",
                        "data-memory-control": "dismiss-cancel",
                        onclick: move |_| {
                            dismiss_armed.set(false);
                            dismiss_draft.set(String::new());
                        },
                        "Cancel"
                    }
                }
            }
        }
    }
}

// ──────────────────────────── Artifacts view ────────────────────────────

#[component]
fn ArtifactCard(artifact: ArtifactEnvelope, on_intent: EventHandler<ShellIntent>) -> Element {
    let title = if artifact.title.is_empty() {
        artifact.kind.clone()
    } else {
        artifact.title.clone()
    };
    rsx! {
        article { class: "artifact-card", "data-artifact-id": "{artifact.id}",
            header { class: "artifact-head",
                h4 { "{title}" }
                span { class: "artifact-badge {artifact_status_class(&artifact.status)}",
                    "{artifact_status_label(&artifact.status)}" }
            }
            if !artifact.summary.is_empty() {
                p { class: "artifact-summary", "{artifact.summary}" }
            }
            div { class: "artifact-meta",
                span { class: "artifact-kind", "{artifact.kind}" }
                span { class: "artifact-agent", "{artifact.agent_id}" }
            }
            if !artifact.view_hints.is_empty() {
                ul { class: "hint-chips",
                    for (i, hint) in artifact.view_hints.iter().enumerate() {
                        li { key: "{i}", "{view_hint_label(hint)}" }
                    }
                }
            }
            if !artifact.actions.is_empty() {
                div { class: "artifact-actions",
                    for action in artifact.actions.iter() {
                        {
                            let artifact_id = artifact.id.clone();
                            let action_id = action.id.clone();
                            // Separate copy for `key:`: in release builds Dioxus
                            // evaluates it after the onclick closure takes
                            // `action_id` (E0382).
                            let action_key = action_id.clone();
                            let action_label = action.label.clone();
                            let class_name = if action.requires_confirmation {
                                "action-ghost mutating"
                            } else {
                                "action-ghost"
                            };
                            rsx! {
                                button {
                                    key: "{action_key}",
                                    class: "{class_name}",
                                    onclick: move |_| on_intent.call(ShellIntent::ArtifactAction {
                                        artifact_id: artifact_id.clone(),
                                        action: action_id.clone(),
                                    }),
                                    "{action_label}"
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Artifact envelopes grouped by lifecycle status, attention-first.
#[component]
pub fn ArtifactsView(
    artifacts: Vec<ArtifactEnvelope>,
    on_intent: EventHandler<ShellIntent>,
) -> Element {
    if artifacts.is_empty() {
        return rsx! {
            div { class: "stage-view view-artifacts active", "data-view": "artifacts",
                header { class: "view-hero",
                    div { class: "view-eyebrow", "Artifacts" }
                    div { class: "view-hero-row",
                        div { class: "view-hero-value", "0" }
                        div { class: "view-hero-meta",
                            div { class: "view-hero-tier", "envelopes" }
                            div { class: "view-hero-sub", "No artifacts produced yet." }
                        }
                    }
                }
            }
        };
    }

    rsx! {
        div { class: "stage-view view-artifacts active", "data-view": "artifacts",
            header { class: "view-hero",
                div { class: "view-eyebrow", "Artifacts" }
                div { class: "view-hero-row",
                    div { class: "view-hero-value", "{artifacts.len()}" }
                    div { class: "view-hero-meta",
                        div { class: "view-hero-tier", "envelopes" }
                        div { class: "view-hero-sub", "grouped by lifecycle status" }
                    }
                }
            }
            for status in ARTIFACT_STATUS_ORDER {
                {
                    let group: Vec<ArtifactEnvelope> = artifacts
                        .iter()
                        .filter(|a| a.status == status)
                        .cloned()
                        .collect();
                    if group.is_empty() {
                        rsx! {}
                    } else {
                        let group_label = artifact_status_label(&status);
                        rsx! {
                            section { class: "view-section artifact-group", "data-status": "{group_label}",
                                h3 { "{group_label}" span { class: "group-count", "{group.len()}" } }
                                div { class: "artifact-grid",
                                    for artifact in group.iter() {
                                        ArtifactCard {
                                            key: "{artifact.id}",
                                            artifact: artifact.clone(),
                                            on_intent,
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_desktop_view_all_has_five_in_rail_order() {
        assert_eq!(
            DesktopView::ALL,
            [
                DesktopView::Terminal,
                DesktopView::Memory,
                DesktopView::Review,
                DesktopView::Artifacts,
                DesktopView::Supervisor,
            ]
        );
        for view in DesktopView::ALL {
            assert!(!view.label().is_empty());
            assert!(!view.slug().is_empty());
        }
        assert_eq!(DesktopView::Terminal.slug(), "terminal");
        assert_eq!(DesktopView::Memory.label(), "Memory");
        assert_eq!(DesktopView::Artifacts.slug(), "artifacts");
        assert_eq!(DesktopView::Supervisor.label(), "Supervisor");
    }

    #[test]
    fn test_shell_intent_describe_is_human_readable() {
        assert_eq!(
            ShellIntent::ArtifactAction {
                artifact_id: "art-1".to_string(),
                action: "apply".to_string(),
            }
            .describe(),
            "apply on artifact art-1"
        );
    }

    #[test]
    fn test_view_hint_label_covers_every_variant() {
        assert_eq!(view_hint_label(&ArtifactViewHint::SummaryCard), "summary");
        assert_eq!(view_hint_label(&ArtifactViewHint::Table), "table");
        assert_eq!(view_hint_label(&ArtifactViewHint::Timeline), "timeline");
        assert_eq!(view_hint_label(&ArtifactViewHint::Diff), "diff");
        assert_eq!(view_hint_label(&ArtifactViewHint::Log), "log");
        assert_eq!(view_hint_label(&ArtifactViewHint::Markdown), "markdown");
        assert_eq!(view_hint_label(&ArtifactViewHint::RawJson), "json");
    }

    #[test]
    fn test_artifact_status_order_is_attention_first() {
        assert_eq!(
            ARTIFACT_STATUS_ORDER,
            [
                ArtifactStatus::Pending,
                ArtifactStatus::Staged,
                ArtifactStatus::Ready,
                ArtifactStatus::Applied,
                ArtifactStatus::Acknowledged,
            ]
        );
    }
}
