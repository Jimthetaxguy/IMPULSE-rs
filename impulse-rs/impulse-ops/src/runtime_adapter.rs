//! The runtime adapter contract (ADR-0025 rules 4 and 5).
//!
//! Every runtime Impulse launches, whether an external CLI in a PTY or a
//! runtime with a native implementation, is driven through one
//! [`RuntimeAdapter`]. The contract has six required operations:
//!
//! - [`RuntimeAdapter::describe`]: a static [`RuntimeDescriptor`];
//! - [`RuntimeAdapter::launch`]: a [`LaunchSpec`] in, a [`RuntimeInstanceId`] out;
//! - [`RuntimeAdapter::write_input`];
//! - [`RuntimeAdapter::resize`];
//! - [`RuntimeAdapter::observe`]: output and lifecycle [`RuntimeEvent`]s;
//! - [`RuntimeAdapter::terminate`]: graceful, then forced after a deadline.
//!
//! [`RuntimeAdapter::status`] is not a seventh primitive: it is the fold of the
//! instance's events through [`RuntimeStatus::observe`].
//!
//! Everything else, including the capability probe of ADR-0025 rule 7
//! ([`RuntimeAdapter::probe`]), is an [`OptionalOperation`] that an adapter declares in its
//! descriptor as [`OperationSupport::Native`] or [`OperationSupport::Emulated`].
//! A declaration can only *lower* what the compatibility preflight reports:
//! the Rust-owned agent registry stays the only source that can grant a level
//! (ADR-0010 rule 3), and a capability that depends on an emulated operation is
//! reported as [`EnforcementStrength::Mediated`], never `Structural`
//! (see [`capability_enforcement`]).
//!
//! The trait is synchronous, like the PTY backend and the desktop runtime that
//! use it: output arrives on a reader thread, not on an async executor.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::agent_registry::AgentPlatformId;
use crate::capability_evidence::CapabilityEvidence;
use crate::role_assignment::EnforcementStrength;

/// Longest accepted [`RuntimeInstanceId`], matching the governed ids.
pub const MAX_RUNTIME_INSTANCE_ID_BYTES: usize = 256;

/// The environment key a launched runtime must never receive (ADR-0018): it
/// would raise the runtime's socket connection to operator class.
pub const FORBIDDEN_LAUNCH_ENV_KEY: &str = "IMPULSE_OPERATOR_CAPABILITY";

/// Errors in the adapter contract's own values and in adapter operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RuntimeAdapterError {
    #[error(
        "invalid runtime instance id `{0}`: ids must be 1 to 256 bytes with no whitespace or control characters"
    )]
    InvalidInstanceId(String),
    #[error("invalid runtime descriptor: {0}")]
    InvalidDescriptor(String),
    #[error("invalid launch spec: {0}")]
    InvalidLaunchSpec(String),
    #[error("runtime launch failed: {0}")]
    LaunchFailed(String),
    #[error("unknown runtime instance `{0}`")]
    UnknownInstance(RuntimeInstanceId),
    #[error("runtime instance `{0}` is already being observed")]
    AlreadyObserved(RuntimeInstanceId),
    #[error("runtime instance `{id}` {operation} failed: {message}")]
    OperationFailed {
        id: RuntimeInstanceId,
        operation: &'static str,
        message: String,
    },
    #[error("runtime instance `{id}` was not confirmed terminated: {message}")]
    TerminationUnconfirmed {
        id: RuntimeInstanceId,
        pid: Option<u32>,
        message: String,
    },
    #[error("optional runtime operation `{0}` is not supported by this adapter")]
    Unsupported(OptionalOperation),
}

/// One launched runtime instance (ADR-0025 rule 2). Opaque: an adapter mints
/// it at launch, and callers only compare and display it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct RuntimeInstanceId(String);

impl RuntimeInstanceId {
    pub fn try_new(value: impl Into<String>) -> Result<Self, RuntimeAdapterError> {
        let value = value.into();
        if value.is_empty()
            || value.len() > MAX_RUNTIME_INSTANCE_ID_BYTES
            || value
                .chars()
                .any(|character| character.is_whitespace() || character.is_control())
        {
            return Err(RuntimeAdapterError::InvalidInstanceId(value));
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for RuntimeInstanceId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for RuntimeInstanceId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::try_new(value).map_err(serde::de::Error::custom)
    }
}

/// How an adapter drives its runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeTransport {
    /// An external CLI in a pseudoterminal (Claude Code, Codex, Gemini, ...).
    Pty,
    /// A runtime Impulse implements itself, such as Ion.
    Native,
}

/// Operations beyond the six required ones (ADR-0025 rule 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionalOperation {
    /// Continue an earlier session of the runtime.
    Resume,
    /// Install lifecycle hooks into the runtime.
    HookInstallation,
    /// Attach MCP servers to the runtime.
    McpAttachment,
    /// Exchange structured turns instead of terminal bytes.
    StructuredTurns,
    /// Probe the runtime for capability evidence before a launch (ADR-0025
    /// rule 7). Evidence can only lower a level, never raise one.
    Probe,
}

impl OptionalOperation {
    pub const ALL: [OptionalOperation; 5] = [
        OptionalOperation::Resume,
        OptionalOperation::HookInstallation,
        OptionalOperation::McpAttachment,
        OptionalOperation::StructuredTurns,
        OptionalOperation::Probe,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            OptionalOperation::Resume => "resume",
            OptionalOperation::HookInstallation => "hook_installation",
            OptionalOperation::McpAttachment => "mcp_attachment",
            OptionalOperation::StructuredTurns => "structured_turns",
            OptionalOperation::Probe => "probe",
        }
    }
}

impl std::fmt::Display for OptionalOperation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// How an adapter provides a declared optional operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationSupport {
    /// The runtime itself performs the operation.
    Native,
    /// Impulse performs it around the runtime (for example by typing into the
    /// terminal or rewriting its config), so the runtime does not enforce it.
    Emulated,
}

impl OperationSupport {
    /// The highest level a capability depending on this operation may be
    /// reported at. Emulation is mediation by Impulse, so it caps at
    /// `Mediated`; native support leaves the registry's level as it is.
    pub fn enforcement_ceiling(self) -> EnforcementStrength {
        match self {
            OperationSupport::Native => EnforcementStrength::Structural,
            OperationSupport::Emulated => EnforcementStrength::Mediated,
        }
    }
}

/// One optional operation an adapter declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclaredOperation {
    pub operation: OptionalOperation,
    pub support: OperationSupport,
}

/// What an adapter says about itself before any launch (`describe`).
///
/// It is static and never a source of trust: [`capability_enforcement`] uses
/// it only to lower the registry's level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RuntimeDescriptorWire")]
pub struct RuntimeDescriptor {
    /// The runtime kind, as the agent registry names it.
    pub platform: AgentPlatformId,
    pub transport: RuntimeTransport,
    /// The runtime's version, when the adapter knows it without a probe.
    /// Probing at launch is ADR-0025 rule 7, not this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Optional operations, at most one entry each. Absent means unsupported.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub optional_operations: Vec<DeclaredOperation>,
}

#[derive(Deserialize)]
struct RuntimeDescriptorWire {
    platform: AgentPlatformId,
    transport: RuntimeTransport,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    optional_operations: Vec<DeclaredOperation>,
}

impl TryFrom<RuntimeDescriptorWire> for RuntimeDescriptor {
    type Error = RuntimeAdapterError;

    fn try_from(wire: RuntimeDescriptorWire) -> Result<Self, Self::Error> {
        let descriptor = Self {
            platform: wire.platform,
            transport: wire.transport,
            version: wire.version,
            optional_operations: wire.optional_operations,
        };
        descriptor.validate()?;
        Ok(descriptor)
    }
}

impl RuntimeDescriptor {
    /// A descriptor with no version and no optional operations.
    pub fn new(platform: AgentPlatformId, transport: RuntimeTransport) -> Self {
        Self {
            platform,
            transport,
            version: None,
            optional_operations: Vec::new(),
        }
    }

    pub fn validate(&self) -> Result<(), RuntimeAdapterError> {
        if let Some(version) = &self.version {
            if version.trim().is_empty() || version.chars().any(char::is_control) {
                return Err(RuntimeAdapterError::InvalidDescriptor(
                    "version must be nonblank with no control characters".to_string(),
                ));
            }
        }
        for (index, declared) in self.optional_operations.iter().enumerate() {
            if self.optional_operations[..index]
                .iter()
                .any(|earlier| earlier.operation == declared.operation)
            {
                return Err(RuntimeAdapterError::InvalidDescriptor(format!(
                    "optional operation `{}` is declared more than once",
                    declared.operation
                )));
            }
        }
        Ok(())
    }

    /// How the adapter supports `operation`, or `None` when it does not.
    ///
    /// A valid descriptor declares each operation at most once, but the
    /// fields are public, so an unvalidated one can repeat an operation. The
    /// weakest entry then wins: a duplicate can never raise trust.
    pub fn support_for(&self, operation: OptionalOperation) -> Option<OperationSupport> {
        self.optional_operations
            .iter()
            .filter(|declared| declared.operation == operation)
            .map(|declared| declared.support)
            .min_by_key(|support| support.enforcement_ceiling())
    }
}

/// The level a capability may be reported at once the operations it depends
/// on are taken into account (ADR-0025 rule 5, ADR-0010 rule 3).
///
/// `registry_level` comes from the agent registry, the only source that can
/// grant a level. The descriptor can only lower it: the result is the lowest
/// of the registry level and the ceiling of every operation in `depends_on`.
/// An operation the descriptor does not declare yields `Unsupported`; an
/// emulated one caps the result at `Mediated`, so emulation is never reported
/// as `Structural`.
pub fn capability_enforcement(
    registry_level: EnforcementStrength,
    descriptor: &RuntimeDescriptor,
    depends_on: &[OptionalOperation],
) -> EnforcementStrength {
    depends_on
        .iter()
        .map(|operation| {
            descriptor
                .support_for(*operation)
                .map_or(EnforcementStrength::Unsupported, |support| {
                    support.enforcement_ceiling()
                })
        })
        .fold(registry_level, EnforcementStrength::min)
}

/// Terminal size in character cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeSize {
    pub rows: u16,
    pub cols: u16,
}

/// What a launch needs: the fields the existing PTY launch paths pass.
///
/// The environment policy is fixed and the same for every adapter: the
/// runtime inherits the launching process's environment **minus every
/// `IMPULSE_*` variable**, and `env` is then overlaid. Routing and identity
/// variables therefore reach a runtime only when the launch names them, and
/// [`FORBIDDEN_LAUNCH_ENV_KEY`] is refused outright.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchSpec {
    /// Executable name or path.
    pub program: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Working directory; it must exist. `None` leaves the choice to the
    /// adapter. The PTY adapter, like every existing PTY launch, then starts
    /// the runtime in its home directory (`HOME` after `env` is overlaid,
    /// else the account's home), not in the launching process's directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    /// Variables overlaid after inherited `IMPULSE_*` variables are removed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Initial terminal size. A PTY adapter raises each side to its minimum.
    pub size: RuntimeSize,
}

impl LaunchSpec {
    pub fn new(program: impl Into<String>, size: RuntimeSize) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env: BTreeMap::new(),
            size,
        }
    }

    pub fn validate(&self) -> Result<(), RuntimeAdapterError> {
        let invalid = |message: String| Err(RuntimeAdapterError::InvalidLaunchSpec(message));
        if self.program.trim().is_empty() {
            return invalid("program must be nonblank".to_string());
        }
        if self.program.contains('\0') {
            return invalid("program must not contain NUL bytes".to_string());
        }
        if self.args.iter().any(|arg| arg.contains('\0')) {
            return invalid("arguments must not contain NUL bytes".to_string());
        }
        if self.size.rows == 0 || self.size.cols == 0 {
            return invalid("terminal rows and columns must be nonzero".to_string());
        }
        for (key, value) in &self.env {
            if key.is_empty() || key.contains('=') || key.contains('\0') {
                return invalid(format!(
                    "environment key `{key}` must be nonempty with no `=` or NUL"
                ));
            }
            if value.contains('\0') {
                return invalid(format!("environment value for `{key}` contains NUL"));
            }
            if key.eq_ignore_ascii_case(FORBIDDEN_LAUNCH_ENV_KEY) {
                return invalid(format!(
                    "`{FORBIDDEN_LAUNCH_ENV_KEY}` is never passed to a launched runtime"
                ));
            }
        }
        Ok(())
    }
}

/// How a runtime process ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeExit {
    /// The exit code, when the process exited rather than being signalled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<u32>,
    /// The signal's description, when a signal ended the process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
}

/// One thing that happened to a runtime instance, in order.
///
/// An instance's events are `Started`, then any number of `Output` and
/// `OutputDropped`, then at most one `Exited`, which is the last event.
/// `Started` and `Exited` are never dropped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RuntimeEvent {
    Started {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
    },
    Output {
        bytes: Vec<u8>,
    },
    /// Output the adapter could not queue and discarded, at this point in the
    /// stream: `chunks` output events holding `bytes` bytes in all. The PTY
    /// adapter drops output only while nobody has taken the stream and its
    /// buffer is full, so an unobserved runtime never stalls on its output.
    OutputDropped {
        chunks: u64,
        bytes: u64,
    },
    Exited(RuntimeExit),
}

/// An instance's lifecycle, derived from its events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RuntimeStatus {
    /// Launched, but `Started` has not been seen.
    #[default]
    Launching,
    Running {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
    },
    Exited(RuntimeExit),
}

impl RuntimeStatus {
    /// Fold one event into the status. `Exited` is final: nothing after it
    /// changes the status.
    pub fn observe(&mut self, event: &RuntimeEvent) {
        match (&*self, event) {
            (RuntimeStatus::Exited(_), _) => {}
            (_, RuntimeEvent::Exited(exit)) => *self = RuntimeStatus::Exited(exit.clone()),
            (RuntimeStatus::Launching, RuntimeEvent::Started { pid }) => {
                *self = RuntimeStatus::Running { pid: *pid }
            }
            _ => {}
        }
    }

    /// The status after `events`, starting from `Launching`.
    pub fn from_events<'a>(events: impl IntoIterator<Item = &'a RuntimeEvent>) -> Self {
        let mut status = RuntimeStatus::default();
        for event in events {
            status.observe(event);
        }
        status
    }

    pub fn is_exited(&self) -> bool {
        matches!(self, RuntimeStatus::Exited(_))
    }
}

/// How [`RuntimeAdapter::terminate`] ended an instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeTermination {
    /// It had already exited; nothing was sent.
    AlreadyExited,
    /// It exited within the grace period after the graceful request.
    Graceful,
    /// It ignored the graceful request and was killed after the deadline.
    Forced,
}

/// The stream [`RuntimeAdapter::observe`] returns. It ends (the sender is
/// dropped) after `Exited`, or when the adapter releases the instance.
pub type RuntimeEventReceiver = Receiver<RuntimeEvent>;

/// The one contract every runtime implements (ADR-0025 rule 4).
///
/// The optional operations default to [`RuntimeAdapterError::Unsupported`]. An
/// adapter that overrides one must also declare it in [`Self::describe`]; the
/// declaration, not the override, is what the preflight reads. Their
/// signatures are provisional: each gains its payload when an adapter first
/// implements it.
pub trait RuntimeAdapter: Send + Sync {
    /// The static descriptor (rule 6). Cheap and the same on every call.
    fn describe(&self) -> RuntimeDescriptor;

    /// Start a runtime. The instance's first event is `Started`.
    fn launch(&self, spec: LaunchSpec) -> Result<RuntimeInstanceId, RuntimeAdapterError>;

    /// Send bytes to the runtime's input.
    fn write_input(&self, id: &RuntimeInstanceId, bytes: &[u8]) -> Result<(), RuntimeAdapterError>;

    /// Change the runtime's terminal size.
    fn resize(&self, id: &RuntimeInstanceId, size: RuntimeSize) -> Result<(), RuntimeAdapterError>;

    /// Take the instance's event stream. There is one consumer per instance:
    /// a second call is refused with [`RuntimeAdapterError::AlreadyObserved`].
    ///
    /// Events produced before this call are buffered up to an adapter-defined
    /// limit. Output past it may be discarded and is then reported in place
    /// by [`RuntimeEvent::OutputDropped`]; `Started` and `Exited` are always
    /// delivered.
    fn observe(&self, id: &RuntimeInstanceId) -> Result<RuntimeEventReceiver, RuntimeAdapterError>;

    /// Ask the runtime to stop, wait up to `grace`, then force it. Returns only
    /// once the exit is confirmed; otherwise
    /// [`RuntimeAdapterError::TerminationUnconfirmed`].
    fn terminate(
        &self,
        id: &RuntimeInstanceId,
        grace: Duration,
    ) -> Result<RuntimeTermination, RuntimeAdapterError>;

    /// The fold of every event the instance has produced so far, whether or
    /// not anyone has taken its stream. It turns `Exited` only when the
    /// `Exited` event is produced, which can be shortly after `terminate`
    /// returns (see the adapter for how long).
    fn status(&self, id: &RuntimeInstanceId) -> Result<RuntimeStatus, RuntimeAdapterError>;

    fn resume(&self, _id: &RuntimeInstanceId) -> Result<(), RuntimeAdapterError> {
        Err(RuntimeAdapterError::Unsupported(OptionalOperation::Resume))
    }

    fn install_hooks(&self, _id: &RuntimeInstanceId) -> Result<(), RuntimeAdapterError> {
        Err(RuntimeAdapterError::Unsupported(
            OptionalOperation::HookInstallation,
        ))
    }

    fn attach_mcp(&self, _id: &RuntimeInstanceId) -> Result<(), RuntimeAdapterError> {
        Err(RuntimeAdapterError::Unsupported(
            OptionalOperation::McpAttachment,
        ))
    }

    fn submit_turn(&self, _id: &RuntimeInstanceId, _turn: &str) -> Result<(), RuntimeAdapterError> {
        Err(RuntimeAdapterError::Unsupported(
            OptionalOperation::StructuredTurns,
        ))
    }

    /// Probe the runtime `spec` would launch, without launching it, and
    /// return what it shows (ADR-0025 rule 7). The result is evidence, never
    /// trust: [`crate::capability_evidence::effective_level`] can only lower
    /// the registry's level with it. Callers go through
    /// [`crate::capability_evidence::run_probe`], which turns every error into
    /// absent evidence.
    fn probe(&self, _spec: &LaunchSpec) -> Result<CapabilityEvidence, RuntimeAdapterError> {
        Err(RuntimeAdapterError::Unsupported(OptionalOperation::Probe))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEVELS: [EnforcementStrength; 4] = [
        EnforcementStrength::Unsupported,
        EnforcementStrength::Advisory,
        EnforcementStrength::Mediated,
        EnforcementStrength::Structural,
    ];

    fn platform() -> AgentPlatformId {
        AgentPlatformId::try_new("claude-code").unwrap()
    }

    fn descriptor_with(operations: &[(OptionalOperation, OperationSupport)]) -> RuntimeDescriptor {
        RuntimeDescriptor {
            optional_operations: operations
                .iter()
                .map(|(operation, support)| DeclaredOperation {
                    operation: *operation,
                    support: *support,
                })
                .collect(),
            ..RuntimeDescriptor::new(platform(), RuntimeTransport::Pty)
        }
    }

    #[test]
    fn instance_ids_reject_blank_whitespace_control_and_oversized_values() {
        assert!(RuntimeInstanceId::try_new("pty-1-2-3").is_ok());
        for bad in ["", " ", "a b", "a\nb", "a\u{7}b"] {
            assert!(RuntimeInstanceId::try_new(bad).is_err(), "{bad:?}");
        }
        assert!(RuntimeInstanceId::try_new("x".repeat(MAX_RUNTIME_INSTANCE_ID_BYTES)).is_ok());
        assert!(RuntimeInstanceId::try_new("x".repeat(MAX_RUNTIME_INSTANCE_ID_BYTES + 1)).is_err());
        assert!(serde_json::from_str::<RuntimeInstanceId>("\"a b\"").is_err());
        let id: RuntimeInstanceId = serde_json::from_str("\"pty-7\"").unwrap();
        assert_eq!(serde_json::to_string(&id).unwrap(), "\"pty-7\"");
    }

    #[test]
    fn emulated_operations_are_never_reported_structural() {
        let emulated = descriptor_with(&[(OptionalOperation::Resume, OperationSupport::Emulated)]);
        assert_eq!(
            capability_enforcement(
                EnforcementStrength::Structural,
                &emulated,
                &[OptionalOperation::Resume]
            ),
            EnforcementStrength::Mediated
        );
        let native = descriptor_with(&[(OptionalOperation::Resume, OperationSupport::Native)]);
        assert_eq!(
            capability_enforcement(
                EnforcementStrength::Structural,
                &native,
                &[OptionalOperation::Resume]
            ),
            EnforcementStrength::Structural
        );
    }

    #[test]
    fn a_descriptor_can_only_lower_the_registry_level() {
        let supports = [
            None,
            Some(OperationSupport::Native),
            Some(OperationSupport::Emulated),
        ];
        for registry in LEVELS {
            for operation in OptionalOperation::ALL {
                for support in supports {
                    let descriptor = match support {
                        Some(support) => descriptor_with(&[(operation, support)]),
                        None => descriptor_with(&[]),
                    };
                    let level = capability_enforcement(registry, &descriptor, &[operation]);
                    assert!(level <= registry, "{registry:?} {operation:?} {support:?}");
                    match support {
                        None => assert_eq!(level, EnforcementStrength::Unsupported),
                        Some(OperationSupport::Emulated) => {
                            assert!(level <= EnforcementStrength::Mediated);
                            assert_eq!(level, registry.min(EnforcementStrength::Mediated));
                        }
                        Some(OperationSupport::Native) => assert_eq!(level, registry),
                    }
                }
            }
        }
    }

    #[test]
    fn capability_enforcement_takes_the_weakest_dependency() {
        let descriptor = descriptor_with(&[
            (
                OptionalOperation::HookInstallation,
                OperationSupport::Native,
            ),
            (OptionalOperation::McpAttachment, OperationSupport::Emulated),
        ]);
        assert_eq!(
            capability_enforcement(EnforcementStrength::Structural, &descriptor, &[]),
            EnforcementStrength::Structural,
            "no dependency leaves the registry level"
        );
        assert_eq!(
            capability_enforcement(
                EnforcementStrength::Structural,
                &descriptor,
                &[
                    OptionalOperation::HookInstallation,
                    OptionalOperation::McpAttachment
                ]
            ),
            EnforcementStrength::Mediated
        );
        assert_eq!(
            capability_enforcement(
                EnforcementStrength::Structural,
                &descriptor,
                &[
                    OptionalOperation::HookInstallation,
                    OptionalOperation::StructuredTurns
                ]
            ),
            EnforcementStrength::Unsupported
        );
    }

    #[test]
    fn a_duplicated_operation_counts_at_its_weakest_entry() {
        for entries in [
            [OperationSupport::Native, OperationSupport::Emulated],
            [OperationSupport::Emulated, OperationSupport::Native],
        ] {
            // Built directly, so it skips the validation that refuses it.
            let descriptor = descriptor_with(&[
                (OptionalOperation::Resume, entries[0]),
                (OptionalOperation::Resume, entries[1]),
            ]);
            assert!(descriptor.validate().is_err());
            assert_eq!(
                descriptor.support_for(OptionalOperation::Resume),
                Some(OperationSupport::Emulated),
                "{entries:?}"
            );
            assert_eq!(
                capability_enforcement(
                    EnforcementStrength::Structural,
                    &descriptor,
                    &[OptionalOperation::Resume]
                ),
                EnforcementStrength::Mediated,
                "{entries:?}"
            );
        }
        let native_twice = descriptor_with(&[
            (OptionalOperation::Resume, OperationSupport::Native),
            (OptionalOperation::Resume, OperationSupport::Native),
        ]);
        assert_eq!(
            native_twice.support_for(OptionalOperation::Resume),
            Some(OperationSupport::Native)
        );
    }

    #[test]
    fn descriptor_round_trips_and_refuses_duplicate_operations() {
        let descriptor = RuntimeDescriptor {
            version: Some("1.2.3".to_string()),
            ..descriptor_with(&[
                (OptionalOperation::Resume, OperationSupport::Native),
                (
                    OptionalOperation::StructuredTurns,
                    OperationSupport::Emulated,
                ),
            ])
        };
        let json = serde_json::to_value(&descriptor).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "platform": "claude-code",
                "transport": "pty",
                "version": "1.2.3",
                "optional_operations": [
                    {"operation": "resume", "support": "native"},
                    {"operation": "structured_turns", "support": "emulated"}
                ]
            })
        );
        let back: RuntimeDescriptor = serde_json::from_value(json).unwrap();
        assert_eq!(back, descriptor);

        let minimal: RuntimeDescriptor =
            serde_json::from_str(r#"{"platform":"ion","transport":"native"}"#).unwrap();
        assert_eq!(minimal.version, None);
        assert!(minimal.optional_operations.is_empty());
        assert_eq!(
            serde_json::to_string(&minimal).unwrap(),
            r#"{"platform":"ion","transport":"native"}"#
        );

        let duplicate = r#"{"platform":"ion","transport":"native","optional_operations":[
            {"operation":"resume","support":"native"},
            {"operation":"resume","support":"emulated"}]}"#;
        assert!(serde_json::from_str::<RuntimeDescriptor>(duplicate).is_err());
        let blank_version = r#"{"platform":"ion","transport":"native","version":" "}"#;
        assert!(serde_json::from_str::<RuntimeDescriptor>(blank_version).is_err());
    }

    #[test]
    fn launch_spec_round_trips_and_validates() {
        let mut spec = LaunchSpec::new("/bin/sh", RuntimeSize { rows: 24, cols: 80 });
        spec.args = vec!["-c".into(), "echo hi".into()];
        spec.cwd = Some(PathBuf::from("/tmp"));
        spec.env.insert("IMPULSE_AGENT_ID".into(), "a1".into());
        spec.validate().unwrap();
        let json = serde_json::to_string(&spec).unwrap();
        let back: LaunchSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(back, spec);

        let minimal: LaunchSpec =
            serde_json::from_str(r#"{"program":"cat","size":{"rows":3,"cols":3}}"#).unwrap();
        assert!(minimal.args.is_empty() && minimal.env.is_empty() && minimal.cwd.is_none());

        let refused = |mutate: fn(&mut LaunchSpec)| {
            let mut spec = LaunchSpec::new("cat", RuntimeSize { rows: 24, cols: 80 });
            mutate(&mut spec);
            assert!(spec.validate().is_err(), "{spec:?}");
        };
        refused(|spec| spec.program = "  ".into());
        refused(|spec| spec.program = "ca\0t".into());
        refused(|spec| spec.args.push("a\0".into()));
        refused(|spec| spec.size.rows = 0);
        refused(|spec| spec.size.cols = 0);
        refused(|spec| {
            spec.env.insert("A=B".into(), "x".into());
        });
        refused(|spec| {
            spec.env.insert(String::new(), "x".into());
        });
        refused(|spec| {
            spec.env.insert("A".into(), "x\0".into());
        });
        refused(|spec| {
            spec.env
                .insert("impulse_operator_capability".into(), "x".into());
        });
    }

    #[test]
    fn events_round_trip_with_a_kind_tag() {
        let events = vec![
            RuntimeEvent::Started { pid: Some(42) },
            RuntimeEvent::Output {
                bytes: b"hi\n".to_vec(),
            },
            RuntimeEvent::OutputDropped {
                chunks: 2,
                bytes: 10,
            },
            RuntimeEvent::Exited(RuntimeExit {
                code: None,
                signal: Some("Killed".into()),
            }),
        ];
        let json = serde_json::to_value(&events).unwrap();
        assert_eq!(json[0], serde_json::json!({"kind": "started", "pid": 42}));
        assert_eq!(
            json[2],
            serde_json::json!({"kind": "output_dropped", "chunks": 2, "bytes": 10})
        );
        assert_eq!(
            json[3],
            serde_json::json!({"kind": "exited", "signal": "Killed"})
        );
        let back: Vec<RuntimeEvent> = serde_json::from_value(json).unwrap();
        assert_eq!(back, events);

        let status = RuntimeStatus::from_events(&events);
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"state": "exited", "signal": "Killed"})
        );
        assert_eq!(
            serde_json::from_value::<RuntimeStatus>(json).unwrap(),
            status
        );
    }

    #[test]
    fn status_is_the_fold_of_events_and_exit_is_final() {
        let exit = RuntimeExit {
            code: Some(0),
            signal: None,
        };
        assert_eq!(RuntimeStatus::from_events(&[]), RuntimeStatus::Launching);
        let started = RuntimeEvent::Started { pid: Some(7) };
        let output = RuntimeEvent::Output { bytes: vec![b'x'] };
        let dropped = RuntimeEvent::OutputDropped {
            chunks: 1,
            bytes: 1,
        };
        let exited = RuntimeEvent::Exited(exit.clone());
        assert_eq!(
            RuntimeStatus::from_events([&started, &output, &dropped]),
            RuntimeStatus::Running { pid: Some(7) }
        );
        let done = RuntimeStatus::from_events([&started, &output, &exited]);
        assert_eq!(done, RuntimeStatus::Exited(exit.clone()));
        assert!(done.is_exited());
        // Nothing after Exited changes the status, and a late Started does
        // not resurrect it.
        let mut after = done.clone();
        after.observe(&RuntimeEvent::Started { pid: Some(8) });
        after.observe(&RuntimeEvent::Exited(RuntimeExit {
            code: Some(1),
            signal: None,
        }));
        assert_eq!(after, done);
        // Exit without a Started (the launch failed after spawning) is still
        // an exit.
        assert_eq!(
            RuntimeStatus::from_events([&exited]),
            RuntimeStatus::Exited(exit)
        );
    }

    struct Minimal;

    impl RuntimeAdapter for Minimal {
        fn describe(&self) -> RuntimeDescriptor {
            RuntimeDescriptor::new(platform(), RuntimeTransport::Native)
        }
        fn launch(&self, _spec: LaunchSpec) -> Result<RuntimeInstanceId, RuntimeAdapterError> {
            RuntimeInstanceId::try_new("m-1")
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
            _id: &RuntimeInstanceId,
            _grace: Duration,
        ) -> Result<RuntimeTermination, RuntimeAdapterError> {
            Ok(RuntimeTermination::AlreadyExited)
        }
        fn status(&self, _id: &RuntimeInstanceId) -> Result<RuntimeStatus, RuntimeAdapterError> {
            Ok(RuntimeStatus::Launching)
        }
    }

    #[test]
    fn optional_operations_default_to_unsupported() {
        let adapter: &dyn RuntimeAdapter = &Minimal;
        let id = adapter
            .launch(LaunchSpec::new("x", RuntimeSize { rows: 1, cols: 1 }))
            .unwrap();
        assert_eq!(
            adapter.resume(&id),
            Err(RuntimeAdapterError::Unsupported(OptionalOperation::Resume))
        );
        assert_eq!(
            adapter.install_hooks(&id),
            Err(RuntimeAdapterError::Unsupported(
                OptionalOperation::HookInstallation
            ))
        );
        assert_eq!(
            adapter.attach_mcp(&id),
            Err(RuntimeAdapterError::Unsupported(
                OptionalOperation::McpAttachment
            ))
        );
        assert_eq!(
            adapter.submit_turn(&id, "hi"),
            Err(RuntimeAdapterError::Unsupported(
                OptionalOperation::StructuredTurns
            ))
        );
        assert_eq!(
            adapter.probe(&LaunchSpec::new("x", RuntimeSize { rows: 1, cols: 1 })),
            Err(RuntimeAdapterError::Unsupported(OptionalOperation::Probe))
        );
    }
}
