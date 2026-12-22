//! Capability evidence and re-evaluation (ADR-0025 rules 7 and 8).
//!
//! At launch an adapter may probe its runtime (version, flags, hooks). What
//! the probe finds is recorded as [`CapabilityEvidence`] with a timestamp.
//! Evidence is never a source of trust (rule 6, ADR-0010 rule 3): it can
//! confirm or **lower** the level the agent registry grants, never raise it.
//! [`effective_level`] is that rule as a function: the lower of the registry
//! level and the observed level, with absent evidence ignored.
//!
//! A probe that fails, or that the adapter cannot run, lowers nothing. It is
//! still recorded, with every capability absent, so the ledger shows that the
//! launch had no evidence rather than evidence that agreed.
//!
//! Evidence is fresh for one launch (rule 8). [`probe_at_launch`] probes for
//! every launch and marks the evidence with the version it replaces when the
//! previous launch of the same runtime kind recorded a different one;
//! [`reevaluate`] re-probes mid-run only when an adapter reports a version that
//! differs from the recorded one. When new evidence lowers a mandatory
//! capability a governed task's role depends on below its requirement
//! ([`lowered_requirements`]), the daemon escalates the task and stops the
//! instance ([`stop_after_downgrade`]).

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::agent_registry::AgentPlatformId;
use crate::role_assignment::{EnforcementStrength, RoleCompatibility, RuntimeCapabilityId};
use crate::runtime_adapter::{
    LaunchSpec, OptionalOperation, RuntimeAdapter, RuntimeAdapterError, RuntimeInstanceId,
    RuntimeTermination,
};

/// Longest recorded runtime version, in bytes.
pub const MAX_EVIDENCE_VERSION_BYTES: usize = 256;
/// Longest recorded probe failure reason, in bytes.
pub const MAX_PROBE_REASON_BYTES: usize = 1024;
/// Most capabilities one piece of evidence may name.
pub const MAX_EVIDENCE_OBSERVATIONS: usize = 64;

/// Errors in evidence values.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CapabilityEvidenceError {
    #[error("invalid capability evidence: {0}")]
    Invalid(String),
}

/// How a probe ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum ProbeOutcome {
    /// The probe ran and its observations stand.
    Ok,
    /// The probe ran and failed (spawn error, timeout, nonzero exit, no
    /// output). Every capability is absent.
    Failed { reason: String },
    /// The adapter declares no probe, or could not run one. Every capability
    /// is absent.
    Unavailable,
}

impl ProbeOutcome {
    pub fn is_ok(&self) -> bool {
        matches!(self, ProbeOutcome::Ok)
    }
}

/// What a probe saw for one capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservedLevel {
    /// No evidence either way. Lowers nothing.
    Absent,
    /// The runtime showed at most this level.
    Observed(EnforcementStrength),
}

/// One capability a probe observed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityObservation {
    pub capability: RuntimeCapabilityId,
    pub observed: ObservedLevel,
}

/// Evidence about one runtime, from one probe (ADR-0025 rule 7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityEvidence {
    /// The runtime kind, as the agent registry names it.
    pub platform: AgentPlatformId,
    /// The instance the evidence is about. A launch probe runs before the
    /// instance exists, so it is set only for mid-run re-evaluation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<RuntimeInstanceId>,
    /// The version the probe reported. Only an `ok` probe carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// When the probe ran, RFC 3339.
    pub probed_at: String,
    pub outcome: ProbeOutcome,
    /// Observed levels. A capability not listed is absent. Only an `ok` probe
    /// may observe a level.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observations: Vec<CapabilityObservation>,
    /// The version recorded by the evidence this one replaces, when it
    /// differed: the previous launch's, or the recorded one mid-run (rule 8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces_version: Option<String>,
}

impl CapabilityEvidence {
    /// Evidence with every capability absent, for a probe that failed or
    /// could not run.
    pub fn absent(
        platform: AgentPlatformId,
        outcome: ProbeOutcome,
        probed_at: impl Into<String>,
    ) -> Self {
        Self {
            platform,
            instance: None,
            version: None,
            probed_at: probed_at.into(),
            outcome,
            observations: Vec::new(),
            replaces_version: None,
        }
    }

    pub fn validate(&self) -> Result<(), CapabilityEvidenceError> {
        let invalid = |message: String| Err(CapabilityEvidenceError::Invalid(message));
        if chrono::DateTime::parse_from_rfc3339(&self.probed_at).is_err() {
            return invalid("probed_at must be an RFC 3339 timestamp".to_string());
        }
        for (field, value) in [
            ("version", self.version.as_deref()),
            ("replaces_version", self.replaces_version.as_deref()),
        ] {
            if let Some(value) = value {
                if !is_bounded_line(value, MAX_EVIDENCE_VERSION_BYTES) {
                    return invalid(format!(
                        "{field} must be 1 to {MAX_EVIDENCE_VERSION_BYTES} bytes, nonblank, with no control characters"
                    ));
                }
            }
        }
        if let ProbeOutcome::Failed { reason } = &self.outcome {
            if !is_bounded_line(reason, MAX_PROBE_REASON_BYTES) {
                return invalid(format!(
                    "failure reason must be 1 to {MAX_PROBE_REASON_BYTES} bytes, nonblank, with no control characters"
                ));
            }
        }
        if self.observations.len() > MAX_EVIDENCE_OBSERVATIONS {
            return invalid(format!(
                "at most {MAX_EVIDENCE_OBSERVATIONS} observations are recorded"
            ));
        }
        for (index, observation) in self.observations.iter().enumerate() {
            if self.observations[..index]
                .iter()
                .any(|earlier| earlier.capability == observation.capability)
            {
                return invalid(format!(
                    "capability `{}` is observed more than once",
                    observation.capability
                ));
            }
        }
        if !self.outcome.is_ok() {
            if self.version.is_some() {
                return invalid("only an ok probe records a version".to_string());
            }
            if self
                .observations
                .iter()
                .any(|observation| observation.observed != ObservedLevel::Absent)
            {
                return invalid("only an ok probe observes a level".to_string());
            }
        }
        Ok(())
    }

    /// What the evidence says about `capability`. Always [`ObservedLevel::Absent`]
    /// for a probe that did not succeed, even if an unvalidated value lists a
    /// level, so a failed probe can never lower anything.
    pub fn observed(&self, capability: &RuntimeCapabilityId) -> ObservedLevel {
        if !self.outcome.is_ok() {
            return ObservedLevel::Absent;
        }
        // A valid value names each capability once; an unvalidated duplicate
        // counts at its lowest observation.
        self.observations
            .iter()
            .filter(|observation| &observation.capability == capability)
            .filter_map(|observation| match observation.observed {
                ObservedLevel::Observed(level) => Some(level),
                ObservedLevel::Absent => None,
            })
            .min()
            .map_or(ObservedLevel::Absent, ObservedLevel::Observed)
    }

    /// The level `capability` may be reported at, given the registry's.
    pub fn effective_level(
        &self,
        capability: &RuntimeCapabilityId,
        registry_level: EnforcementStrength,
    ) -> EnforcementStrength {
        effective_level(registry_level, self.observed(capability))
    }
}

fn is_bounded_line(value: &str, max_bytes: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max_bytes && !value.chars().any(char::is_control)
}

/// The level a capability may be reported at once evidence is taken into
/// account: the lower of the registry level and the observed level. Absent
/// evidence leaves the registry level. The result never exceeds
/// `registry_level` (ADR-0025 rules 6 and 7).
pub fn effective_level(
    registry_level: EnforcementStrength,
    observed: ObservedLevel,
) -> EnforcementStrength {
    match observed {
        ObservedLevel::Absent => registry_level,
        ObservedLevel::Observed(level) => registry_level.min(level),
    }
}

/// A mandatory role requirement that evidence lowered below its minimum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityDowngrade {
    pub capability: RuntimeCapabilityId,
    /// The role's minimum.
    pub required: EnforcementStrength,
    /// The level recorded at registration.
    pub recorded: EnforcementStrength,
    /// The level after the evidence.
    pub effective: EnforcementStrength,
}

impl std::fmt::Display for CapabilityDowngrade {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} lowered from {} to {} (role requires {})",
            self.capability,
            strength_label(self.recorded),
            strength_label(self.effective),
            strength_label(self.required)
        )
    }
}

fn strength_label(strength: EnforcementStrength) -> &'static str {
    match strength {
        EnforcementStrength::Unsupported => "unsupported",
        EnforcementStrength::Advisory => "advisory",
        EnforcementStrength::Mediated => "mediated",
        EnforcementStrength::Structural => "structural",
    }
}

/// The mandatory requirements of `compatibility` that `evidence` lowers below
/// their minimum (rule 8: the capabilities the task depends on). Optional
/// requirements never stop work, and evidence about another runtime kind
/// lowers nothing here.
pub fn lowered_requirements(
    compatibility: &RoleCompatibility,
    evidence: &CapabilityEvidence,
) -> Vec<CapabilityDowngrade> {
    if compatibility.platform != evidence.platform {
        return Vec::new();
    }
    compatibility
        .checks
        .iter()
        .filter(|check| check.mandatory)
        .filter_map(|check| {
            let effective = evidence.effective_level(&check.capability, check.available);
            (effective < check.required).then(|| CapabilityDowngrade {
                capability: check.capability.clone(),
                required: check.required,
                recorded: check.available,
                effective,
            })
        })
        .collect()
}

/// Whether recorded evidence still describes the runtime (rule 8).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvidenceFreshness {
    /// Nothing was recorded for this runtime kind before.
    NoPrevious,
    /// Neither side knows a version, so a change cannot be seen.
    VersionUnknown,
    /// The version is the one recorded.
    Unchanged,
    /// The version differs from the recorded one: the recorded evidence is
    /// stale and the runtime must be probed again.
    VersionChanged {
        previous: Option<String>,
        current: Option<String>,
    },
}

impl EvidenceFreshness {
    pub fn needs_reprobe(&self) -> bool {
        matches!(self, EvidenceFreshness::VersionChanged { .. })
    }
}

/// Compare the version now known for a runtime with what `previous` recorded.
/// A version that appears or disappears counts as a change.
pub fn assess_freshness(
    previous: Option<&CapabilityEvidence>,
    current_version: Option<&str>,
) -> EvidenceFreshness {
    let Some(previous) = previous else {
        return EvidenceFreshness::NoPrevious;
    };
    match (previous.version.as_deref(), current_version) {
        (None, None) => EvidenceFreshness::VersionUnknown,
        (previous_version, current) if previous_version == current => EvidenceFreshness::Unchanged,
        (previous_version, current) => EvidenceFreshness::VersionChanged {
            previous: previous_version.map(str::to_string),
            current: current.map(str::to_string),
        },
    }
}

/// Run the adapter's probe, turning every failure into absent evidence.
///
/// An adapter that does not declare [`OptionalOperation::Probe`] is not asked;
/// its evidence is `unavailable`. A probe error, or evidence that fails
/// validation or names another runtime kind, is recorded as `failed`. Nothing
/// here can raise a level: the result only feeds [`effective_level`].
pub fn run_probe(
    adapter: &dyn RuntimeAdapter,
    spec: &LaunchSpec,
    now: &dyn Fn() -> String,
) -> CapabilityEvidence {
    let descriptor = adapter.describe();
    let platform = descriptor.platform.clone();
    if descriptor.support_for(OptionalOperation::Probe).is_none() {
        return CapabilityEvidence::absent(platform, ProbeOutcome::Unavailable, now());
    }
    let failed = |reason: String| {
        CapabilityEvidence::absent(
            platform.clone(),
            ProbeOutcome::Failed {
                reason: bounded_reason(&reason),
            },
            now(),
        )
    };
    match adapter.probe(spec) {
        Ok(evidence) if evidence.platform != platform => failed(format!(
            "probe reported runtime kind `{}`",
            evidence.platform
        )),
        Ok(evidence) => match evidence.validate() {
            Ok(()) => evidence,
            Err(error) => failed(error.to_string()),
        },
        Err(RuntimeAdapterError::Unsupported(_)) => {
            CapabilityEvidence::absent(platform, ProbeOutcome::Unavailable, now())
        }
        Err(error) => failed(error.to_string()),
    }
}

/// Probe for a launch (rules 7 and 8). Evidence is fresh for one launch, so
/// every launch probes; when the previous launch of the same runtime kind
/// recorded another version, the new evidence names it in `replaces_version`.
/// `previous` for another runtime kind is ignored.
pub fn probe_at_launch(
    adapter: &dyn RuntimeAdapter,
    spec: &LaunchSpec,
    previous: Option<&CapabilityEvidence>,
    now: &dyn Fn() -> String,
) -> CapabilityEvidence {
    let mut evidence = run_probe(adapter, spec, now);
    let previous = previous.filter(|previous| previous.platform == evidence.platform);
    mark_replaced(&mut evidence, previous);
    evidence
}

/// Re-evaluate mid-run (rule 8) for an adapter that reported `reported_version`
/// for a running instance. Returns `None`, without probing, while the version
/// matches `recorded`; otherwise probes again and returns evidence for
/// `instance` that names the version it replaces.
pub fn reevaluate(
    adapter: &dyn RuntimeAdapter,
    spec: &LaunchSpec,
    instance: &RuntimeInstanceId,
    recorded: &CapabilityEvidence,
    reported_version: Option<&str>,
    now: &dyn Fn() -> String,
) -> Option<CapabilityEvidence> {
    if !assess_freshness(Some(recorded), reported_version).needs_reprobe() {
        return None;
    }
    let mut evidence = run_probe(adapter, spec, now);
    evidence.instance = Some(instance.clone());
    mark_replaced(&mut evidence, Some(recorded));
    if evidence.replaces_version.is_none() {
        // The re-probe could not confirm a version; still record which
        // version the stale evidence held.
        evidence.replaces_version = recorded.version.clone();
    }
    Some(evidence)
}

fn mark_replaced(evidence: &mut CapabilityEvidence, previous: Option<&CapabilityEvidence>) {
    if let EvidenceFreshness::VersionChanged {
        previous: Some(previous_version),
        ..
    } = assess_freshness(previous, evidence.version.as_deref())
    {
        evidence.replaces_version = Some(previous_version);
    }
}

fn bounded_reason(reason: &str) -> String {
    let mut cleaned: String = reason
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    if cleaned.trim().is_empty() {
        cleaned = "probe failed".to_string();
    }
    truncate_to_bytes(&cleaned, MAX_PROBE_REASON_BYTES).to_string()
}

/// The longest prefix of `value` that fits in `max_bytes` on a char boundary.
pub fn truncate_to_bytes(value: &str, max_bytes: usize) -> &str {
    if value.len() <= max_bytes {
        return value;
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    &value[..end]
}

/// Stop an instance whose task escalated on a downgrade (rule 8): graceful,
/// then forced after `grace`, through the adapter's `terminate`.
pub fn stop_after_downgrade(
    adapter: &dyn RuntimeAdapter,
    instance: &RuntimeInstanceId,
    grace: Duration,
) -> Result<RuntimeTermination, RuntimeAdapterError> {
    adapter.terminate(instance, grace)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use super::*;
    use crate::role_assignment::CapabilityCompatibility;
    use crate::runtime_adapter::{
        DeclaredOperation, OperationSupport, RuntimeDescriptor, RuntimeEventReceiver, RuntimeSize,
        RuntimeStatus, RuntimeTransport,
    };

    const LEVELS: [EnforcementStrength; 4] = [
        EnforcementStrength::Unsupported,
        EnforcementStrength::Advisory,
        EnforcementStrength::Mediated,
        EnforcementStrength::Structural,
    ];
    const NOW: &str = "2026-12-22T00:00:00+00:00";

    fn now() -> String {
        NOW.to_string()
    }

    fn platform(value: &str) -> AgentPlatformId {
        AgentPlatformId::try_new(value).unwrap()
    }

    fn capability(value: &str) -> RuntimeCapabilityId {
        RuntimeCapabilityId::try_new(value).unwrap()
    }

    fn observed(levels: &[(&str, ObservedLevel)]) -> CapabilityEvidence {
        CapabilityEvidence {
            platform: platform("codex"),
            instance: None,
            version: Some("1.0.0".to_string()),
            probed_at: now(),
            outcome: ProbeOutcome::Ok,
            observations: levels
                .iter()
                .map(|(name, observed)| CapabilityObservation {
                    capability: capability(name),
                    observed: *observed,
                })
                .collect(),
            replaces_version: None,
        }
    }

    fn compatibility(
        checks: &[(&str, EnforcementStrength, EnforcementStrength, bool)],
    ) -> RoleCompatibility {
        RoleCompatibility {
            platform: platform("codex"),
            role: crate::role_assignment::AgentRoleId::try_new("builder").unwrap(),
            checks: checks
                .iter()
                .map(
                    |(name, required, available, mandatory)| CapabilityCompatibility {
                        capability: capability(name),
                        required: *required,
                        available: *available,
                        mandatory: *mandatory,
                    },
                )
                .collect(),
        }
    }

    #[test]
    fn effective_level_never_exceeds_the_registry_level() {
        let observations = std::iter::once(ObservedLevel::Absent)
            .chain(LEVELS.into_iter().map(ObservedLevel::Observed));
        for observed in observations {
            for registry in LEVELS {
                let level = effective_level(registry, observed);
                assert!(level <= registry, "{registry:?} {observed:?}");
                match observed {
                    ObservedLevel::Absent => assert_eq!(level, registry),
                    ObservedLevel::Observed(seen) => {
                        assert!(level <= seen);
                        assert_eq!(level, registry.min(seen));
                    }
                }
            }
        }
    }

    #[test]
    fn evidence_effective_level_never_exceeds_the_registry_level_for_any_outcome() {
        let outcomes = [
            ProbeOutcome::Ok,
            ProbeOutcome::Failed {
                reason: "boom".to_string(),
            },
            ProbeOutcome::Unavailable,
        ];
        for outcome in outcomes {
            for seen in LEVELS {
                // Built directly, so a failed outcome may carry a level that
                // validation would refuse: it must still lower nothing.
                let mut evidence = observed(&[("workspace.target", ObservedLevel::Observed(seen))]);
                evidence.outcome = outcome.clone();
                for registry in LEVELS {
                    let level = evidence.effective_level(&capability("workspace.target"), registry);
                    assert!(level <= registry);
                    if outcome.is_ok() {
                        assert_eq!(level, registry.min(seen));
                    } else {
                        assert_eq!(level, registry, "a failed probe lowers nothing");
                    }
                    assert_eq!(
                        evidence.effective_level(&capability("not.observed"), registry),
                        registry
                    );
                }
            }
        }
    }

    #[test]
    fn duplicate_observations_count_at_their_lowest() {
        let evidence = observed(&[
            (
                "a",
                ObservedLevel::Observed(EnforcementStrength::Structural),
            ),
            ("a", ObservedLevel::Observed(EnforcementStrength::Advisory)),
        ]);
        assert!(evidence.validate().is_err());
        assert_eq!(
            evidence.observed(&capability("a")),
            ObservedLevel::Observed(EnforcementStrength::Advisory)
        );
    }

    #[test]
    fn evidence_round_trips_and_minimal_json_loads() {
        let mut evidence = observed(&[
            (
                "workspace.target",
                ObservedLevel::Observed(EnforcementStrength::Mediated),
            ),
            ("process.lifecycle", ObservedLevel::Absent),
        ]);
        evidence.instance = Some(RuntimeInstanceId::try_new("pty-1").unwrap());
        evidence.replaces_version = Some("0.9.0".to_string());
        evidence.validate().unwrap();
        let json = serde_json::to_value(&evidence).unwrap();
        assert_eq!(json["outcome"], serde_json::json!({"result": "ok"}));
        assert_eq!(
            json["observations"][0]["observed"],
            serde_json::json!({"observed": "mediated"})
        );
        assert_eq!(json["observations"][1]["observed"], "absent");
        let back: CapabilityEvidence = serde_json::from_value(json).unwrap();
        assert_eq!(back, evidence);

        let minimal: CapabilityEvidence = serde_json::from_str(
            r#"{"platform":"codex","probed_at":"2026-12-22T00:00:00Z","outcome":{"result":"unavailable"}}"#,
        )
        .unwrap();
        minimal.validate().unwrap();
        assert_eq!(minimal.version, None);
        assert!(minimal.observations.is_empty());
        let failed = CapabilityEvidence::absent(
            platform("codex"),
            ProbeOutcome::Failed {
                reason: "timed out".to_string(),
            },
            NOW,
        );
        let json = serde_json::to_string(&failed).unwrap();
        assert!(json.contains(r#""outcome":{"result":"failed","reason":"timed out"}"#));
        assert_eq!(
            serde_json::from_str::<CapabilityEvidence>(&json).unwrap(),
            failed
        );
    }

    #[test]
    fn validation_refuses_bad_values() {
        let mut bad_time = observed(&[]);
        bad_time.probed_at = "yesterday".to_string();
        assert!(bad_time.validate().is_err());
        let mut bad_version = observed(&[]);
        bad_version.version = Some("1.0\n".to_string());
        assert!(bad_version.validate().is_err());
        bad_version.version = Some("x".repeat(MAX_EVIDENCE_VERSION_BYTES + 1));
        assert!(bad_version.validate().is_err());
        let mut failed_with_level =
            observed(&[("a", ObservedLevel::Observed(EnforcementStrength::Advisory))]);
        failed_with_level.version = None;
        failed_with_level.outcome = ProbeOutcome::Unavailable;
        assert!(failed_with_level.validate().is_err());
        let mut failed_with_version = observed(&[]);
        failed_with_version.outcome = ProbeOutcome::Failed {
            reason: "no".to_string(),
        };
        assert!(failed_with_version.validate().is_err());
        let blank_reason = CapabilityEvidence::absent(
            platform("codex"),
            ProbeOutcome::Failed {
                reason: " ".to_string(),
            },
            NOW,
        );
        assert!(blank_reason.validate().is_err());
    }

    #[test]
    fn only_mandatory_requirements_lowered_below_their_minimum_are_downgrades() {
        use EnforcementStrength::*;
        let role = compatibility(&[
            ("workspace.target", Mediated, Mediated, true),
            ("process.lifecycle", Advisory, Mediated, true),
            ("filesystem.scoped", Structural, Mediated, false),
        ]);
        let lowered = lowered_requirements(
            &role,
            &observed(&[
                ("workspace.target", ObservedLevel::Observed(Advisory)),
                // Lowered, but still meets its requirement.
                ("process.lifecycle", ObservedLevel::Observed(Advisory)),
                // Optional: never a downgrade.
                ("filesystem.scoped", ObservedLevel::Observed(Unsupported)),
            ]),
        );
        assert_eq!(
            lowered,
            vec![CapabilityDowngrade {
                capability: capability("workspace.target"),
                required: Mediated,
                recorded: Mediated,
                effective: Advisory,
            }]
        );
        assert_eq!(
            lowered[0].to_string(),
            "workspace.target lowered from mediated to advisory (role requires mediated)"
        );
        // A higher observation confirms and never raises.
        assert!(lowered_requirements(
            &role,
            &observed(&[("workspace.target", ObservedLevel::Observed(Structural))])
        )
        .is_empty());
        // Absent evidence and failed probes lower nothing.
        assert!(lowered_requirements(
            &role,
            &CapabilityEvidence::absent(platform("codex"), ProbeOutcome::Unavailable, NOW)
        )
        .is_empty());
        // Evidence about another runtime kind does not apply.
        let mut other = observed(&[("workspace.target", ObservedLevel::Observed(Unsupported))]);
        other.platform = platform("claude-code");
        assert!(lowered_requirements(&role, &other).is_empty());
    }

    #[test]
    fn freshness_follows_the_recorded_version() {
        let recorded = observed(&[]);
        assert_eq!(
            assess_freshness(None, Some("1.0.0")),
            EvidenceFreshness::NoPrevious
        );
        assert_eq!(
            assess_freshness(Some(&recorded), Some("1.0.0")),
            EvidenceFreshness::Unchanged
        );
        let changed = assess_freshness(Some(&recorded), Some("1.1.0"));
        assert!(changed.needs_reprobe());
        assert_eq!(
            changed,
            EvidenceFreshness::VersionChanged {
                previous: Some("1.0.0".to_string()),
                current: Some("1.1.0".to_string()),
            }
        );
        assert!(assess_freshness(Some(&recorded), None).needs_reprobe());
        let unknown = CapabilityEvidence::absent(platform("codex"), ProbeOutcome::Unavailable, NOW);
        assert_eq!(
            assess_freshness(Some(&unknown), None),
            EvidenceFreshness::VersionUnknown
        );
        assert!(!EvidenceFreshness::VersionUnknown.needs_reprobe());
    }

    /// An adapter whose probe returns a scripted version and counts calls.
    struct Probing {
        declares_probe: bool,
        result: Mutex<Result<CapabilityEvidence, RuntimeAdapterError>>,
        probes: AtomicUsize,
        terminated: Mutex<Vec<(RuntimeInstanceId, Duration)>>,
    }

    impl Probing {
        fn new(
            declares_probe: bool,
            result: Result<CapabilityEvidence, RuntimeAdapterError>,
        ) -> Self {
            Self {
                declares_probe,
                result: Mutex::new(result),
                probes: AtomicUsize::new(0),
                terminated: Mutex::new(Vec::new()),
            }
        }

        fn version(version: &str) -> Self {
            let mut evidence = observed(&[]);
            evidence.version = Some(version.to_string());
            Self::new(true, Ok(evidence))
        }
    }

    impl RuntimeAdapter for Probing {
        fn describe(&self) -> RuntimeDescriptor {
            let mut descriptor = RuntimeDescriptor::new(platform("codex"), RuntimeTransport::Pty);
            if self.declares_probe {
                descriptor.optional_operations.push(DeclaredOperation {
                    operation: OptionalOperation::Probe,
                    support: OperationSupport::Native,
                });
            }
            descriptor
        }
        fn launch(&self, _spec: LaunchSpec) -> Result<RuntimeInstanceId, RuntimeAdapterError> {
            RuntimeInstanceId::try_new("probing-1")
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
            grace: Duration,
        ) -> Result<RuntimeTermination, RuntimeAdapterError> {
            self.terminated.lock().unwrap().push((id.clone(), grace));
            Ok(RuntimeTermination::Graceful)
        }
        fn status(&self, _id: &RuntimeInstanceId) -> Result<RuntimeStatus, RuntimeAdapterError> {
            Ok(RuntimeStatus::Launching)
        }
        fn probe(&self, _spec: &LaunchSpec) -> Result<CapabilityEvidence, RuntimeAdapterError> {
            self.probes.fetch_add(1, Ordering::SeqCst);
            self.result.lock().unwrap().clone()
        }
    }

    fn spec() -> LaunchSpec {
        LaunchSpec::new("codex", RuntimeSize { rows: 24, cols: 80 })
    }

    #[test]
    fn an_undeclared_probe_is_not_run_and_records_unavailable() {
        let adapter = Probing::version("1.0.0");
        let adapter = Probing {
            declares_probe: false,
            ..adapter
        };
        let evidence = run_probe(&adapter, &spec(), &now);
        assert_eq!(adapter.probes.load(Ordering::SeqCst), 0);
        assert_eq!(evidence.outcome, ProbeOutcome::Unavailable);
        evidence.validate().unwrap();
    }

    #[test]
    fn probe_failures_record_absent_evidence_and_lower_nothing() {
        use EnforcementStrength::*;
        let role = compatibility(&[("workspace.target", Mediated, Mediated, true)]);
        let launch_failed = Probing::new(
            true,
            Err(RuntimeAdapterError::LaunchFailed(
                "no such file".to_string(),
            )),
        );
        let unsupported = Probing::new(
            true,
            Err(RuntimeAdapterError::Unsupported(OptionalOperation::Probe)),
        );
        let mut invalid = observed(&[]);
        invalid.probed_at = "not a time".to_string();
        let invalid = Probing::new(true, Ok(invalid));
        let mut foreign = observed(&[("workspace.target", ObservedLevel::Observed(Unsupported))]);
        foreign.platform = platform("gemini");
        let foreign = Probing::new(true, Ok(foreign));
        for (adapter, failed) in [
            (&launch_failed, true),
            (&unsupported, false),
            (&invalid, true),
            (&foreign, true),
        ] {
            let evidence = run_probe(adapter, &spec(), &now);
            evidence.validate().unwrap();
            assert_eq!(evidence.platform, platform("codex"));
            assert!(evidence.observations.is_empty());
            if failed {
                assert!(
                    matches!(evidence.outcome, ProbeOutcome::Failed { .. }),
                    "{evidence:?}"
                );
            } else {
                assert_eq!(evidence.outcome, ProbeOutcome::Unavailable);
            }
            assert!(lowered_requirements(&role, &evidence).is_empty());
            assert_eq!(
                evidence.effective_level(&capability("workspace.target"), Structural),
                Structural
            );
        }
    }

    #[test]
    fn a_launch_probe_names_the_version_it_replaces() {
        let adapter = Probing::version("2.0.0");
        let first = probe_at_launch(&adapter, &spec(), None, &now);
        assert_eq!(first.version.as_deref(), Some("2.0.0"));
        assert_eq!(first.replaces_version, None);
        let same = probe_at_launch(&adapter, &spec(), Some(&first), &now);
        assert_eq!(same.replaces_version, None);
        let mut older = first.clone();
        older.version = Some("1.0.0".to_string());
        let changed = probe_at_launch(&adapter, &spec(), Some(&older), &now);
        assert_eq!(changed.replaces_version.as_deref(), Some("1.0.0"));
        changed.validate().unwrap();
        // Another runtime kind's evidence is not the previous launch.
        let mut other = older.clone();
        other.platform = platform("gemini");
        assert_eq!(
            probe_at_launch(&adapter, &spec(), Some(&other), &now).replaces_version,
            None
        );
        assert_eq!(
            adapter.probes.load(Ordering::SeqCst),
            4,
            "every launch probes"
        );
    }

    #[test]
    fn a_mid_run_version_change_triggers_a_reprobe() {
        let adapter = Probing::version("2.0.0");
        let instance = RuntimeInstanceId::try_new("pty-9").unwrap();
        let mut recorded = observed(&[]);
        recorded.version = Some("1.0.0".to_string());
        assert_eq!(
            reevaluate(&adapter, &spec(), &instance, &recorded, Some("1.0.0"), &now),
            None
        );
        assert_eq!(
            adapter.probes.load(Ordering::SeqCst),
            0,
            "unchanged: no probe"
        );
        let fresh = reevaluate(&adapter, &spec(), &instance, &recorded, Some("2.0.0"), &now)
            .expect("a changed version re-probes");
        assert_eq!(adapter.probes.load(Ordering::SeqCst), 1);
        assert_eq!(fresh.instance.as_ref(), Some(&instance));
        assert_eq!(fresh.version.as_deref(), Some("2.0.0"));
        assert_eq!(fresh.replaces_version.as_deref(), Some("1.0.0"));
        fresh.validate().unwrap();

        let failing = Probing::new(true, Err(RuntimeAdapterError::LaunchFailed("gone".into())));
        let fresh = reevaluate(&failing, &spec(), &instance, &recorded, Some("3.0.0"), &now)
            .expect("a changed version re-probes");
        assert!(matches!(fresh.outcome, ProbeOutcome::Failed { .. }));
        assert_eq!(fresh.replaces_version.as_deref(), Some("1.0.0"));
        fresh.validate().unwrap();
    }

    #[test]
    fn a_downgrade_stops_the_instance_through_terminate() {
        let adapter = Probing::version("1.0.0");
        let instance = RuntimeInstanceId::try_new("pty-3").unwrap();
        let grace = Duration::from_millis(250);
        assert_eq!(
            stop_after_downgrade(&adapter, &instance, grace),
            Ok(RuntimeTermination::Graceful)
        );
        assert_eq!(*adapter.terminated.lock().unwrap(), vec![(instance, grace)]);
    }

    #[test]
    fn failure_reasons_are_bounded_and_single_line() {
        let reason = bounded_reason(&format!("a\nb{}", "é".repeat(MAX_PROBE_REASON_BYTES)));
        assert!(reason.len() <= MAX_PROBE_REASON_BYTES);
        assert!(!reason.chars().any(char::is_control));
        assert_eq!(bounded_reason("\n"), "probe failed");
    }
}
