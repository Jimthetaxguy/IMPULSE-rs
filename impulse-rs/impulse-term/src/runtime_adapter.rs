//! The PTY runtime adapter (ADR-0025 rules 4 and 5).
//!
//! [`PtyRuntimeAdapter`] implements [`RuntimeAdapter`] for external CLIs over
//! the existing [`TerminalBackend`]; it adds no second PTY implementation.
//! `launch` is `TerminalBackend::spawn_with_callbacks` (same environment
//! scrub, working-directory check and size clamp), `write_input` is the
//! backend's serialized user-input write, and `resize` is its resize. What the
//! backend did not have, the adapter adds around it:
//!
//! - an ordered event stream: `Started` (with the pid), every output chunk,
//!   and `Exited` with the exit code or signal once the child is reaped and its
//!   output drained;
//! - a status that is the fold of that stream, kept whether or not anyone
//!   observes it;
//! - termination in two steps: `SIGTERM` to the child's process group, then
//!   `SIGKILL` once the grace period passes, confirmed by reaping. Only that
//!   group is signalled: a process the child moved to another group or
//!   session (a daemon) is left running.
//!
//! # Buffering and backpressure
//!
//! Each instance queues up to [`EVENT_BUFFER`] events for its observer. The
//! PTY reader never waits on that queue while nobody has taken the stream: it
//! would stop draining the terminal, the child would stall on its next write,
//! and an instance nobody watches could never finish. Until `observe` is
//! called, output that does not fit is discarded and counted, and the count
//! is queued in its place as one `OutputDropped` event as soon as there is
//! room again (or just before `Exited`). Once the stream is taken, the reader
//! waits for room instead, so an observer that keeps reading sees every byte,
//! and a stalled observer stalls the child as a stalled terminal would.
//!
//! `Exited` is never dropped. The exit watcher folds it into the status
//! first, so `status` reads `Exited` even while the queue is full, and then
//! queues it without holding any lock the reader or `status` needs. If the
//! queue is full it waits for room, which comes when an observer reads, or
//! gives up when the stream is dropped (`release`, or the observer dropping
//! it). A late observer therefore always gets `Started`, the buffered
//! output, a marker for anything dropped, and `Exited`.
//!
//! # Version probe
//!
//! An adapter configured with [`PtyRuntimeAdapter::with_version_probe`]
//! declares [`OptionalOperation::Probe`] and implements it as a generic,
//! read-only version probe (ADR-0025 rule 7): it runs the launch's program
//! with the configured arguments (such as `--version`), outside any PTY and
//! without a shell, with the same `IMPULSE_*` scrub and `env` overlay as a
//! launch, stdin closed, and a bounded wait. The first nonblank line of its
//! output is the version. A probe that cannot start, times out, exits nonzero
//! or prints nothing is recorded as a failed probe, which lowers nothing. Once
//! the probe exits, its process group is killed, so nothing it started in the
//! background outlives it or holds its output open. The
//! probe observes no capability levels, so its evidence can never raise one.
//!
//! The desktop runtime still drives `TerminalBackend` directly; moving it onto
//! this adapter, and probing at its launches, is a later step.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use impulse_ops::agent_registry::AgentPlatformId;
use impulse_ops::capability_evidence::{
    truncate_to_bytes, CapabilityEvidence, ProbeOutcome, MAX_EVIDENCE_VERSION_BYTES,
    MAX_PROBE_REASON_BYTES,
};
use impulse_ops::runtime_adapter::{
    DeclaredOperation, LaunchSpec, OperationSupport, OptionalOperation, RuntimeAdapter,
    RuntimeAdapterError, RuntimeDescriptor, RuntimeEvent, RuntimeEventReceiver, RuntimeExit,
    RuntimeInstanceId, RuntimeSize, RuntimeStatus, RuntimeTermination, RuntimeTransport,
};
use parking_lot::{Condvar, Mutex};

use crate::backend::TerminalBackend;

/// Unread events an instance queues. Past this, output is dropped and counted
/// while the stream is unobserved, and waits for room once it is observed
/// (see the module documentation).
pub const EVENT_BUFFER: usize = 1024;

/// How long `terminate` waits for the reap after the forced kill.
pub const DEFAULT_REAP_TIMEOUT: Duration = Duration::from_secs(5);

/// How often exit is polled.
pub const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// How long `Exited` waits for the end of output after the child is reaped.
/// A process the child left running can hold the terminal open; its output
/// is then cut off rather than delaying `Exited` indefinitely.
pub const OUTPUT_DRAIN: Duration = Duration::from_millis(500);

/// Longest wait [`PtyRuntimeAdapter::with_version_probe`] accepts.
pub const MAX_PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// Most version-probe output read; the rest is discarded unread.
pub const MAX_PROBE_OUTPUT_BYTES: usize = 4096;

/// Drives external CLIs in pseudoterminals through [`TerminalBackend`].
pub struct PtyRuntimeAdapter {
    descriptor: RuntimeDescriptor,
    instances: Mutex<HashMap<RuntimeInstanceId, Arc<PtyInstance>>>,
    reap_timeout: Duration,
    event_buffer: usize,
    version_probe: Option<VersionProbe>,
}

/// The configured version probe (see the module documentation).
#[derive(Debug, Clone)]
struct VersionProbe {
    args: Vec<String>,
    timeout: Duration,
}

struct PtyInstance {
    backend: Arc<TerminalBackend>,
    events: Mutex<Option<RuntimeEventReceiver>>,
    /// The publisher's status, shared without its sender: the stream ends
    /// when the reader and the exit watcher are done, not when the instance
    /// is released.
    status: Arc<Mutex<RuntimeStatus>>,
    /// Set once the stream is taken; from then on output waits for room.
    observed: Arc<AtomicBool>,
}

impl PtyRuntimeAdapter {
    /// An adapter for one runtime kind. It declares no optional operations:
    /// none of resume, hook installation, MCP attachment or structured turns
    /// is done through the PTY path today.
    pub fn new(platform: AgentPlatformId) -> Self {
        Self {
            descriptor: RuntimeDescriptor::new(platform, RuntimeTransport::Pty),
            instances: Mutex::new(HashMap::new()),
            reap_timeout: DEFAULT_REAP_TIMEOUT,
            event_buffer: EVENT_BUFFER,
            version_probe: None,
        }
    }

    /// Declare [`OptionalOperation::Probe`] and implement it by running the
    /// launch's program with `args` (for example `["--version"]`), waiting at
    /// most `timeout` (capped at [`MAX_PROBE_TIMEOUT`]). Arguments containing
    /// NUL are dropped from the probe's configuration.
    pub fn with_version_probe(mut self, args: Vec<String>, timeout: Duration) -> Self {
        let args = args.into_iter().filter(|arg| !arg.contains('\0')).collect();
        self.version_probe = Some(VersionProbe {
            args,
            timeout: timeout.min(MAX_PROBE_TIMEOUT),
        });
        if self
            .descriptor
            .support_for(OptionalOperation::Probe)
            .is_none()
        {
            self.descriptor.optional_operations.push(DeclaredOperation {
                operation: OptionalOperation::Probe,
                support: OperationSupport::Native,
            });
        }
        self
    }

    /// Change how many unread events each later launch queues (at least
    /// one, which `Started` always fills first). The default is
    /// [`EVENT_BUFFER`].
    pub fn with_event_buffer(mut self, events: usize) -> Self {
        self.event_buffer = events.max(1);
        self
    }

    /// Change how long `terminate` waits for the reap after the forced kill.
    pub fn with_reap_timeout(mut self, timeout: Duration) -> Self {
        self.reap_timeout = timeout;
        self
    }

    /// The backend behind an instance, for screen and scrollback reads.
    pub fn backend(&self, id: &RuntimeInstanceId) -> Option<Arc<TerminalBackend>> {
        self.instances
            .lock()
            .get(id)
            .map(|instance| Arc::clone(&instance.backend))
    }

    /// Forget an instance. Dropping its backend kills and reaps a child that
    /// is still running, and its event stream ends.
    pub fn release(&self, id: &RuntimeInstanceId) -> bool {
        let removed = self.instances.lock().remove(id);
        removed.is_some()
    }

    fn instance(&self, id: &RuntimeInstanceId) -> Result<Arc<PtyInstance>, RuntimeAdapterError> {
        self.instances
            .lock()
            .get(id)
            .cloned()
            .ok_or_else(|| RuntimeAdapterError::UnknownInstance(id.clone()))
    }
}

impl RuntimeAdapter for PtyRuntimeAdapter {
    fn describe(&self) -> RuntimeDescriptor {
        self.descriptor.clone()
    }

    fn launch(&self, spec: LaunchSpec) -> Result<RuntimeInstanceId, RuntimeAdapterError> {
        spec.validate()?;
        let (sender, receiver) = mpsc::sync_channel(self.event_buffer);
        let publisher = EventPublisher::new(sender);
        // Output can arrive before `spawn_with_callbacks` returns, while the
        // pid for `Started` is not known yet. The gate holds it back so that
        // `Started` is always the first event.
        let gate = Arc::new(StartGate::default());
        let output_callback = {
            let gate = Arc::clone(&gate);
            let publisher = publisher.clone();
            Arc::new(move |bytes: &[u8]| {
                gate.wait();
                publisher.publish(RuntimeEvent::Output {
                    bytes: bytes.to_vec(),
                });
            })
        };
        let (eof_sender, eof_receiver) = mpsc::channel::<()>();
        let exit_callback = Arc::new(move || {
            let _ = eof_sender.send(());
        });
        let env: Vec<(&str, String)> = spec
            .env
            .iter()
            .map(|(key, value)| (key.as_str(), value.clone()))
            .collect();
        let spawned = TerminalBackend::spawn_with_callbacks(
            &spec.program,
            &spec.args,
            spec.cwd.as_deref(),
            &env,
            spec.size.rows,
            spec.size.cols,
            None,
            Some(output_callback),
            Some(exit_callback),
        );
        let backend = match spawned {
            Ok(backend) => Arc::new(backend),
            Err(error) => {
                gate.open();
                return Err(RuntimeAdapterError::LaunchFailed(error.to_string()));
            }
        };
        publisher.publish(RuntimeEvent::Started {
            pid: backend.process_id(),
        });
        gate.open();

        let id = mint_instance_id();
        {
            let backend = Arc::downgrade(&backend);
            let publisher = publisher.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("pty-exit-{id}"))
                .spawn(move || publish_exit(backend, eof_receiver, publisher));
            if let Err(error) = spawned {
                // Dropping the backend kills and reaps the child.
                return Err(RuntimeAdapterError::LaunchFailed(format!(
                    "could not start the exit watcher: {error}"
                )));
            }
        }
        let status = Arc::clone(&publisher.status);
        let observed = Arc::clone(&publisher.observed);
        drop(publisher);
        self.instances.lock().insert(
            id.clone(),
            Arc::new(PtyInstance {
                backend,
                events: Mutex::new(Some(receiver)),
                status,
                observed,
            }),
        );
        Ok(id)
    }

    fn write_input(&self, id: &RuntimeInstanceId, bytes: &[u8]) -> Result<(), RuntimeAdapterError> {
        self.instance(id)?
            .backend
            .write_queue()
            .write_user_input(bytes)
            .map_err(|error| RuntimeAdapterError::OperationFailed {
                id: id.clone(),
                operation: "write_input",
                message: error.to_string(),
            })
    }

    fn resize(&self, id: &RuntimeInstanceId, size: RuntimeSize) -> Result<(), RuntimeAdapterError> {
        let instance = self.instance(id)?;
        if size.rows == 0 || size.cols == 0 {
            return Err(RuntimeAdapterError::OperationFailed {
                id: id.clone(),
                operation: "resize",
                message: "terminal rows and columns must be nonzero".to_string(),
            });
        }
        instance
            .backend
            .resize(size.cols, size.rows)
            .map_err(|error| RuntimeAdapterError::OperationFailed {
                id: id.clone(),
                operation: "resize",
                message: error.to_string(),
            })
    }

    fn observe(&self, id: &RuntimeInstanceId) -> Result<RuntimeEventReceiver, RuntimeAdapterError> {
        let instance = self.instance(id)?;
        let receiver = instance
            .events
            .lock()
            .take()
            .ok_or_else(|| RuntimeAdapterError::AlreadyObserved(id.clone()))?;
        instance.observed.store(true, Ordering::Release);
        Ok(receiver)
    }

    /// Signals only the child's process group (see the module
    /// documentation). Returns once the child is reaped; the `Exited` event,
    /// and so `status`, follows within [`POLL_INTERVAL`] plus at most
    /// [`OUTPUT_DRAIN`] while the rest of its output is read.
    fn terminate(
        &self,
        id: &RuntimeInstanceId,
        grace: Duration,
    ) -> Result<RuntimeTermination, RuntimeAdapterError> {
        let instance = self.instance(id)?;
        terminate_backend(id, &instance.backend, grace, self.reap_timeout)
    }

    /// May still read `Running` for a short time after `terminate` returns:
    /// the exit watcher polls for the reap every [`POLL_INTERVAL`] and then
    /// waits up to [`OUTPUT_DRAIN`] for the end of the child's output.
    fn status(&self, id: &RuntimeInstanceId) -> Result<RuntimeStatus, RuntimeAdapterError> {
        Ok(self.instance(id)?.status.lock().clone())
    }

    /// The version probe (see the module documentation). Unsupported unless
    /// configured with [`Self::with_version_probe`].
    fn probe(&self, spec: &LaunchSpec) -> Result<CapabilityEvidence, RuntimeAdapterError> {
        let Some(probe) = self.version_probe.as_ref() else {
            return Err(RuntimeAdapterError::Unsupported(OptionalOperation::Probe));
        };
        spec.validate()?;
        let probed_at = chrono::Utc::now().to_rfc3339();
        let platform = self.descriptor.platform.clone();
        Ok(match run_version_probe(spec, probe) {
            Ok(version) => CapabilityEvidence {
                version: Some(version),
                ..CapabilityEvidence::absent(platform, ProbeOutcome::Ok, probed_at)
            },
            Err(reason) => CapabilityEvidence::absent(
                platform,
                ProbeOutcome::Failed {
                    reason: truncate_to_bytes(&reason, MAX_PROBE_REASON_BYTES).to_string(),
                },
                probed_at,
            ),
        })
    }
}

/// Run the version probe and return the version, or why there is none.
fn run_version_probe(spec: &LaunchSpec, probe: &VersionProbe) -> Result<String, String> {
    use std::io::{BufRead, Read};
    use std::process::{Command, Stdio};

    let mut command = Command::new(&spec.program);
    command
        .args(&probe.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(cwd) = spec.cwd.as_deref() {
        if !cwd.is_dir() {
            return Err(format!(
                "working directory {} does not exist or is not a directory",
                cwd.display()
            ));
        }
        command.current_dir(cwd);
    }
    // The same environment policy as a launch: no inherited `IMPULSE_*`
    // variable, then the launch's own overlay.
    for key in crate::backend::inherited_impulse_env_keys(std::env::vars_os().map(|(key, _)| key)) {
        command.env_remove(&key);
    }
    command.envs(&spec.env);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own process group, so a timeout kills anything it started.
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("could not start `{}`: {error}", spec.program))?;
    let stdout = child.stdout.take();
    // The reader sends the first nonblank line as soon as it arrives (or
    // `None` at end of output), so a version is never held back by a process
    // that keeps the pipe open.
    let (line_sender, line_receiver) = mpsc::channel::<Option<String>>();
    let reader = std::thread::Builder::new()
        .name("pty-version-probe".to_string())
        .spawn(move || {
            let Some(stdout) = stdout else {
                let _ = line_sender.send(None);
                return;
            };
            let mut output = std::io::BufReader::new(stdout.take(MAX_PROBE_OUTPUT_BYTES as u64));
            let mut version = None;
            let mut line = Vec::new();
            loop {
                line.clear();
                match output.read_until(b'\n', &mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Some(found) = version_line(&line) {
                            version = Some(found);
                            break;
                        }
                    }
                }
            }
            let found = version.is_some();
            let _ = line_sender.send(version);
            if found {
                // Keep reading, within the same cap, until the output closes:
                // a probe that prints more after its version would otherwise
                // hit a broken pipe and exit nonzero. The output closes once
                // the probe exits and its process group is killed below.
                let _ = std::io::copy(&mut output, &mut std::io::sink());
            }
        });
    if let Err(error) = reader {
        kill_probe(&mut child);
        return Err(format!("could not read the probe's output: {error}"));
    }

    let deadline = Instant::now() + probe.timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(error) => {
                kill_probe(&mut child);
                return Err(format!("could not wait for the probe: {error}"));
            }
        }
        if Instant::now() >= deadline {
            kill_probe(&mut child);
            return Err(format!("timed out after {} ms", probe.timeout.as_millis()));
        }
        std::thread::sleep(POLL_INTERVAL);
    };
    // The probe has exited. Anything it started and left behind in its group
    // (a background helper holding stdout open, say) is ended now, which also
    // closes the output so the reader thread finishes.
    #[cfg(unix)]
    kill_exited_probe_group(child.id());
    if !status.success() {
        return Err(match status.code() {
            Some(code) => format!("exited with status {code}"),
            None => "ended by a signal".to_string(),
        });
    }
    // The line is normally already sent; the drain only covers output still
    // in flight when the probe exited.
    let line = line_receiver
        .recv_timeout(OUTPUT_DRAIN)
        .ok()
        .flatten()
        .ok_or_else(|| "printed no version".to_string())?;
    Ok(truncate_to_bytes(&line, MAX_EVIDENCE_VERSION_BYTES).to_string())
}

/// One line of probe output with control characters removed and trimmed, or
/// `None` when nothing is left.
fn version_line(line: &[u8]) -> Option<String> {
    let line = String::from_utf8_lossy(line)
        .chars()
        .filter(|character| !character.is_control())
        .collect::<String>();
    let line = line.trim();
    (!line.is_empty()).then(|| line.to_string())
}

/// Kill a probe that overran or failed, and reap it. Called only before the
/// probe is reaped, so its pid still names its own process group.
fn kill_probe(child: &mut std::process::Child) {
    #[cfg(unix)]
    kill_probe_group(child);
    let _ = child.kill();
    let _ = child.wait();
}

/// `SIGKILL` the probe's process group, which also ends anything it started.
#[cfg(unix)]
fn kill_probe_group(child: &std::process::Child) {
    signal_probe_group(child.id());
}

/// `SIGKILL` whatever is left of an exited probe's process group: anything it
/// started and left running, such as a helper still holding its output open.
///
/// The probe itself is already reaped. Its pid still names only its own group
/// while any member of that group is alive, because POSIX does not hand out a
/// pid that is in use as a process group id. When nothing is left, the group
/// is gone and `kill` fails with `ESRCH`, which is ignored.
#[cfg(unix)]
fn kill_exited_probe_group(pid: u32) {
    signal_probe_group(pid);
}

#[cfg(unix)]
fn signal_probe_group(pid: u32) {
    let Some(pgid) = libc::pid_t::try_from(pid).ok().filter(|pgid| *pgid > 1) else {
        // `kill(0, ..)` and `kill(-1, ..)` would reach this process's own
        // group or every process the user owns.
        return;
    };
    // SAFETY: `kill` takes plain integers; `-pgid` names the group the probe
    // leads (it was spawned with `process_group(0)`), and `pgid > 1`.
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
}

#[cfg(unix)]
fn terminate_backend(
    id: &RuntimeInstanceId,
    backend: &TerminalBackend,
    grace: Duration,
    reap_timeout: Duration,
) -> Result<RuntimeTermination, RuntimeAdapterError> {
    let unconfirmed = |message: String| RuntimeAdapterError::TerminationUnconfirmed {
        id: id.clone(),
        pid: backend.process_id(),
        message,
    };
    match backend.signal_process_group(libc::SIGTERM) {
        Ok(false) => return Ok(RuntimeTermination::AlreadyExited),
        Ok(true) => {}
        Err(error) => return Err(unconfirmed(format!("SIGTERM failed: {error}"))),
    }
    if wait_for_exit(backend, grace).map_err(&unconfirmed)? {
        return Ok(RuntimeTermination::Graceful);
    }
    match backend.signal_process_group(libc::SIGKILL) {
        // It exited just as the grace period ran out.
        Ok(false) => return Ok(RuntimeTermination::Graceful),
        Ok(true) => {}
        Err(error) => return Err(unconfirmed(format!("SIGKILL failed: {error}"))),
    }
    if wait_for_exit(backend, reap_timeout).map_err(&unconfirmed)? {
        Ok(RuntimeTermination::Forced)
    } else {
        Err(unconfirmed(format!(
            "killed but not exited after {} ms",
            reap_timeout.as_millis()
        )))
    }
}

/// Without process-group signals there is no graceful step: the backend's own
/// termination (kill, then a bounded reap) is the forced one.
#[cfg(not(unix))]
fn terminate_backend(
    id: &RuntimeInstanceId,
    backend: &TerminalBackend,
    _grace: Duration,
    _reap_timeout: Duration,
) -> Result<RuntimeTermination, RuntimeAdapterError> {
    use crate::backend::TerminationOutcome;
    match backend.terminate() {
        Ok(TerminationOutcome::AlreadyExited) => Ok(RuntimeTermination::AlreadyExited),
        Ok(TerminationOutcome::KillRequested) => Ok(RuntimeTermination::Forced),
        Err(error) => Err(RuntimeAdapterError::TerminationUnconfirmed {
            id: id.clone(),
            pid: backend.process_id(),
            message: error.to_string(),
        }),
    }
}

/// Poll until the child is reaped or `timeout` passes; `Ok(true)` if reaped.
#[cfg_attr(not(unix), allow(dead_code))]
fn wait_for_exit(backend: &TerminalBackend, timeout: Duration) -> Result<bool, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match backend.try_exit_status() {
            Ok(Some(_)) => return Ok(true),
            Ok(None) => {}
            Err(error) => return Err(format!("could not poll the child: {error}")),
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Publish `Exited` once the child is reaped and its output has ended (or
/// [`OUTPUT_DRAIN`] has passed since the reap). Holds the backend weakly: a
/// released instance's backend kills its own child, and nobody is left to
/// tell.
fn publish_exit(
    backend: Weak<TerminalBackend>,
    eof: mpsc::Receiver<()>,
    publisher: EventPublisher,
) {
    let mut output_ended = false;
    let mut reaped: Option<(portable_pty::ExitStatus, Instant)> = None;
    loop {
        if output_ended {
            std::thread::sleep(POLL_INTERVAL);
        } else {
            match eof.recv_timeout(POLL_INTERVAL) {
                Ok(()) | Err(RecvTimeoutError::Disconnected) => output_ended = true,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        if reaped.is_none() {
            let Some(backend) = backend.upgrade() else {
                return;
            };
            match backend.try_exit_status() {
                Ok(Some(status)) => reaped = Some((status, Instant::now())),
                Ok(None) => {}
                Err(error) => log::error!(
                    "could not poll PTY child '{}' for exit: {error}",
                    backend.command()
                ),
            }
        }
        if let Some((status, reaped_at)) = &reaped {
            if output_ended || reaped_at.elapsed() >= OUTPUT_DRAIN {
                publisher.finish(runtime_exit(status));
                return;
            }
        }
    }
}

fn runtime_exit(status: &portable_pty::ExitStatus) -> RuntimeExit {
    match status.signal() {
        Some(signal) => RuntimeExit {
            code: None,
            signal: Some(signal.to_string()),
        },
        None => RuntimeExit {
            code: Some(status.exit_code()),
            signal: None,
        },
    }
}

/// Folds every event into the instance's status, then queues it. After
/// `Exited`, nothing more is queued, so the stream keeps its order even when
/// output arrives late from a process the child left behind.
#[derive(Clone)]
struct EventPublisher {
    sender: SyncSender<RuntimeEvent>,
    status: Arc<Mutex<RuntimeStatus>>,
    /// Whether the stream has been taken; until then nothing waits for room.
    observed: Arc<AtomicBool>,
    /// Serializes the exited check with queueing, so no event is queued after
    /// `Exited`, and holds the output dropped since the last queued event.
    /// Status reads never take it, and nothing holds it while waiting for
    /// room before the stream is observed.
    queue: Arc<Mutex<DroppedOutput>>,
}

/// Output discarded because the queue was full and the stream unobserved.
#[derive(Default)]
struct DroppedOutput {
    chunks: u64,
    bytes: u64,
}

impl DroppedOutput {
    fn count(&mut self, event: &RuntimeEvent) {
        match event {
            RuntimeEvent::Output { bytes } => {
                self.chunks += 1;
                self.bytes += bytes.len() as u64;
            }
            RuntimeEvent::OutputDropped { chunks, bytes } => {
                self.chunks += chunks;
                self.bytes += bytes;
            }
            // Only `Started` and output go through `publish`, and `Started`
            // is queued first, into an empty queue of at least one slot.
            RuntimeEvent::Started { .. } | RuntimeEvent::Exited(_) => {
                debug_assert!(false, "only output is ever dropped: {event:?}")
            }
        }
    }

    /// The marker for everything dropped so far, resetting the count.
    fn take_marker(&mut self) -> Option<RuntimeEvent> {
        if self.chunks == 0 {
            return None;
        }
        let marker = RuntimeEvent::OutputDropped {
            chunks: self.chunks,
            bytes: self.bytes,
        };
        *self = Self::default();
        Some(marker)
    }
}

enum Queued {
    Yes,
    Full(RuntimeEvent),
    /// The stream was dropped (released instance, or an observer that
    /// stopped); the event is discarded.
    Gone,
}

impl EventPublisher {
    fn new(sender: SyncSender<RuntimeEvent>) -> Self {
        Self {
            sender,
            status: Arc::new(Mutex::new(RuntimeStatus::default())),
            observed: Arc::new(AtomicBool::new(false)),
            queue: Arc::new(Mutex::new(DroppedOutput::default())),
        }
    }

    /// Queue `Started` or an output chunk, dropping and counting output that
    /// does not fit while the stream is unobserved.
    fn publish(&self, event: RuntimeEvent) {
        let mut dropped = self.queue.lock();
        {
            let mut status = self.status.lock();
            if status.is_exited() {
                return;
            }
            status.observe(&event);
        }
        if let Some(marker) = dropped.take_marker() {
            match self.queue_event(marker) {
                Queued::Yes => {}
                Queued::Full(marker) => {
                    dropped.count(&marker);
                    dropped.count(&event);
                    return;
                }
                Queued::Gone => return,
            }
        }
        if let Queued::Full(event) = self.queue_event(event) {
            dropped.count(&event);
        }
    }

    /// Queue `Exited`. It is folded into the status before anything else, so
    /// `status` is right even when the queue is full; from then on every
    /// `publish` returns at once. The event itself (after the marker for any
    /// dropped output) is queued with no lock held, waiting for room until
    /// an observer reads or the stream is dropped.
    fn finish(&self, exit: RuntimeExit) {
        let exited = RuntimeEvent::Exited(exit);
        {
            let mut status = self.status.lock();
            if status.is_exited() {
                return;
            }
            status.observe(&exited);
        }
        // Wait out a `publish` already past its exited check, then take what
        // it left; no later `publish` queues or drops anything.
        let marker = self.queue.lock().take_marker();
        if let Some(marker) = marker {
            if self.sender.send(marker).is_err() {
                return;
            }
        }
        let _ = self.sender.send(exited);
    }

    fn queue_event(&self, event: RuntimeEvent) -> Queued {
        if self.observed.load(Ordering::Acquire) {
            return match self.sender.send(event) {
                Ok(()) => Queued::Yes,
                Err(_) => Queued::Gone,
            };
        }
        match self.sender.try_send(event) {
            Ok(()) => Queued::Yes,
            Err(TrySendError::Full(event)) => Queued::Full(event),
            Err(TrySendError::Disconnected(_)) => Queued::Gone,
        }
    }
}

/// Holds output callbacks until `Started` has been queued.
#[derive(Default)]
struct StartGate {
    open: Mutex<bool>,
    ready: Condvar,
}

impl StartGate {
    fn wait(&self) {
        let mut open = self.open.lock();
        while !*open {
            self.ready.wait(&mut open);
        }
    }

    fn open(&self) {
        *self.open.lock() = true;
        self.ready.notify_all();
    }
}

/// `pty-<pid>-<process start, hex nanoseconds>-<sequence>`: unique within the
/// process, and across processes unless a pid is reused in the same
/// nanosecond.
fn mint_instance_id() -> RuntimeInstanceId {
    static START: OnceLock<u128> = OnceLock::new();
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let start = START.get_or_init(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    });
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    RuntimeInstanceId::try_new(format!("pty-{}-{start:x}-{sequence}", std::process::id()))
        .expect("minted runtime instance ids contain no whitespace")
}
