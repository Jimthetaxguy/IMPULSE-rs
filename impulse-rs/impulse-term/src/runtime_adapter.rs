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
//!   `SIGKILL` once the grace period passes, confirmed by reaping.
//!
//! The desktop runtime still drives `TerminalBackend` directly; moving it onto
//! this adapter is a later step.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use impulse_ops::agent_registry::AgentPlatformId;
use impulse_ops::runtime_adapter::{
    LaunchSpec, RuntimeAdapter, RuntimeAdapterError, RuntimeDescriptor, RuntimeEvent,
    RuntimeEventReceiver, RuntimeExit, RuntimeInstanceId, RuntimeSize, RuntimeStatus,
    RuntimeTermination, RuntimeTransport,
};
use parking_lot::{Condvar, Mutex};

use crate::backend::TerminalBackend;

/// Unread events an instance buffers. Past this, the reader blocks, and so
/// does the child's output, as with any terminal nobody reads.
pub const EVENT_BUFFER: usize = 1024;

/// How long `terminate` waits for the reap after the forced kill.
pub const DEFAULT_REAP_TIMEOUT: Duration = Duration::from_secs(5);

/// How often exit is polled.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// How long `Exited` waits for the end of output after the child is reaped.
/// A process the child left running can hold the terminal open; its output
/// is then cut off rather than delaying `Exited` indefinitely.
const OUTPUT_DRAIN: Duration = Duration::from_millis(500);

/// Drives external CLIs in pseudoterminals through [`TerminalBackend`].
pub struct PtyRuntimeAdapter {
    descriptor: RuntimeDescriptor,
    instances: Mutex<HashMap<RuntimeInstanceId, Arc<PtyInstance>>>,
    reap_timeout: Duration,
}

struct PtyInstance {
    backend: Arc<TerminalBackend>,
    events: Mutex<Option<RuntimeEventReceiver>>,
    /// The publisher's status, shared without its sender: the stream ends
    /// when the reader and the exit watcher are done, not when the instance
    /// is released.
    status: Arc<Mutex<RuntimeStatus>>,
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
        }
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
        let (sender, receiver) = mpsc::sync_channel(EVENT_BUFFER);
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
        drop(publisher);
        self.instances.lock().insert(
            id.clone(),
            Arc::new(PtyInstance {
                backend,
                events: Mutex::new(Some(receiver)),
                status,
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
        self.instance(id)?
            .events
            .lock()
            .take()
            .ok_or_else(|| RuntimeAdapterError::AlreadyObserved(id.clone()))
    }

    fn terminate(
        &self,
        id: &RuntimeInstanceId,
        grace: Duration,
    ) -> Result<RuntimeTermination, RuntimeAdapterError> {
        let instance = self.instance(id)?;
        terminate_backend(id, &instance.backend, grace, self.reap_timeout)
    }

    fn status(&self, id: &RuntimeInstanceId) -> Result<RuntimeStatus, RuntimeAdapterError> {
        Ok(self.instance(id)?.status.lock().clone())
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
                publisher.publish(RuntimeEvent::Exited(runtime_exit(status)));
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
    /// Serializes the exited check with the send, so no event is queued after
    /// `Exited`. Status reads never take it, so a full buffer cannot stall
    /// them.
    order: Arc<Mutex<()>>,
}

impl EventPublisher {
    fn new(sender: SyncSender<RuntimeEvent>) -> Self {
        Self {
            sender,
            status: Arc::new(Mutex::new(RuntimeStatus::default())),
            order: Arc::new(Mutex::new(())),
        }
    }

    fn publish(&self, event: RuntimeEvent) {
        let _order = self.order.lock();
        {
            let mut status = self.status.lock();
            if status.is_exited() {
                return;
            }
            status.observe(&event);
        }
        // A dropped receiver (released instance) just discards the event.
        let _ = self.sender.send(event);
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
