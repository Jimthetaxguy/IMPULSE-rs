//! Daemon IPC server — long-running Unix socket process.
//!
//! Accepts JSON-line messages over [`DaemonRequest`] / [`DaemonResponse`] protocol.
//! Owns in-memory [`crate::state::State`] with dirty-flag sync. Handles session
//! lifecycle, file tracking, conflict detection, chat, and tool invocation.
//!
//! ## Module layout
//!
//! - [`protocol`] — Wire-format types: `DaemonRequest`, `DaemonResponse`, helpers
//! - [`handlers`] — Request dispatch and grouped sub-handlers
//! - This file — `Daemon` struct, startup, socket accept loop, shutdown

pub mod actor_provenance;
pub mod blackboard_wiring;
pub mod governed_wiring;
pub mod handlers;
pub mod memory_wiring;
pub mod protocol;
pub(crate) mod refusal;

// Re-export protocol types so existing `crate::daemon::DaemonRequest` paths keep working.
pub use protocol::*;

use anyhow::{Context, Result};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::{Notify, RwLock};

use crate::state::SharedState;
use actor_provenance::{ConnectionProvenance, OperatorCapability};

/// Per-request line size cap, shared by the daemon's own read loop and (via
/// [`read_bounded_line`]) reusable by other JSON-line protocol readers in
/// this codebase (see `mcp::server`).
pub const MAX_REQUEST_SIZE: usize = 10 * 1024 * 1024; // 10MB limit per request

/// Result of a single bounded line read. See [`read_bounded_line`].
pub enum BoundedLine {
    /// A complete line was read (trailing `\n`/`\r\n` stripped), and its
    /// byte length did not exceed `max_bytes`.
    Line(String),
    /// The stream reached EOF with no more data to read (connection closed
    /// cleanly between requests).
    Eof,
    /// More than `max_bytes` bytes were read without finding a `\n` (or
    /// EOF). The caller must not attempt to keep reading from this
    /// connection to "recover" the rest of the line -- the remaining bytes
    /// on the wire are themselves unbounded and of unknown length, so
    /// draining them would reintroduce the exact unbounded-read problem
    /// this type exists to prevent. The only bounded response is to close
    /// the connection.
    TooLarge,
}

/// Read a single `\n`-delimited line from `reader`, but never buffer more
/// than `max_bytes + 1` bytes into memory regardless of how much data the
/// peer sends before the next newline (or EOF).
///
/// **Bug being fixed:** the daemon's connection loop previously called
/// `reader.read_line(&mut line).await?` — which has no upper bound — and
/// only checked `line.len() > MAX_REQUEST_SIZE` *after* `read_line` had
/// already appended the full, arbitrarily large line into `line`. A local
/// client with socket access could send many gigabytes of non-newline bytes
/// on one connection and OOM the daemon before the size check ever fired;
/// the guard existed but ran too late to bound memory. Wrapping the reader
/// in [`tokio::io::AsyncReadExt::take`] (`max_bytes + 1` per call) bounds
/// how many bytes the inner `read_until` will ever pull from the stream
/// before giving up, so peak memory for a single line read is capped at
/// `max_bytes + 1` bytes no matter what the peer sends -- turning "eventual
/// check after unbounded growth" into an actually-bounded read.
///
/// `reader` must already be a buffered reader (e.g. `BufReader`), since
/// `Take<R>` only implements `AsyncBufRead` when `R: AsyncBufRead`.
pub async fn read_bounded_line<R>(reader: &mut R, max_bytes: usize) -> std::io::Result<BoundedLine>
where
    R: AsyncBufRead + Unpin,
{
    let mut buf: Vec<u8> = Vec::new();
    // `+1` so we can distinguish "exactly max_bytes bytes then a newline"
    // (allowed) from "more than max_bytes bytes with no newline yet"
    // (rejected) using only the length of what came back.
    let mut limited = reader.take(max_bytes as u64 + 1);
    let n = limited.read_until(b'\n', &mut buf).await?;

    if n == 0 {
        return Ok(BoundedLine::Eof);
    }

    if buf.last() == Some(&b'\n') {
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
        if buf.len() > max_bytes {
            return Ok(BoundedLine::TooLarge);
        }
        return Ok(BoundedLine::Line(
            String::from_utf8_lossy(&buf).into_owned(),
        ));
    }

    // No newline was found within `max_bytes + 1` bytes: either the peer
    // sent more than the cap without a delimiter (reject), or the
    // underlying stream hit EOF with a final, unterminated line at or under
    // the cap (accept, matching `read_line`'s existing EOF-without-newline
    // behavior).
    if buf.len() > max_bytes {
        Ok(BoundedLine::TooLarge)
    } else {
        Ok(BoundedLine::Line(
            String::from_utf8_lossy(&buf).into_owned(),
        ))
    }
}

/// Takes the per-project daemon lock, failing at once if another process
/// holds it. The returned file holds the lock until it is dropped. On a
/// filesystem that does not support `flock` (some network mounts) the
/// daemon runs unlocked, as before the lock existed, with a warning; the
/// liveness check still applies.
fn acquire_daemon_lock(path: &std::path::Path) -> Result<Option<std::fs::File>> {
    use std::os::unix::io::AsRawFd;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("Failed to open daemon lock {}", path.display()))?;
    // SAFETY: `file` stays open for the whole call, so the descriptor is
    // valid; flock only takes an advisory lock on it and touches no memory.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = std::io::Error::last_os_error();
        match classify_lock_failure(error.raw_os_error()) {
            LockFailure::Held => anyhow::bail!(
                "Another daemon is already running (lock held: {})",
                path.display()
            ),
            LockFailure::Unsupported => {
                tracing::warn!(
                    "daemon lock unavailable on {} ({error}); continuing without it",
                    path.display()
                );
                return Ok(None);
            }
            LockFailure::Other => {
                return Err(error).with_context(|| format!("Failed to lock {}", path.display()))
            }
        }
    }
    Ok(Some(file))
}

/// What a failed non-blocking `flock` means for starting the daemon.
#[derive(Debug, PartialEq, Eq)]
enum LockFailure {
    /// Another process holds the lock.
    Held,
    /// This filesystem cannot lock; the daemon runs unlocked.
    Unsupported,
    /// Anything else, which refuses to start.
    Other,
}

fn classify_lock_failure(code: Option<i32>) -> LockFailure {
    match code {
        // EWOULDBLOCK is flock's answer when another process holds the lock;
        // lock emulation on some network filesystems (CIFS) answers EACCES.
        Some(code) if code == libc::EWOULDBLOCK || code == libc::EACCES => LockFailure::Held,
        Some(code)
            if [libc::ENOTSUP, libc::EOPNOTSUPP, libc::ENOLCK, libc::EINVAL].contains(&code) =>
        {
            LockFailure::Unsupported
        }
        _ => LockFailure::Other,
    }
}

pub struct DaemonConfig {
    pub socket_path: PathBuf,
    pub state: SharedState,
}

pub struct Daemon {
    config: DaemonConfig,
    shutdown_flag: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
    tool_registry: Arc<crate::tooling::ToolRegistry>,
    tool_context: crate::tooling::ToolContext,
    terminal_telemetry: Arc<RwLock<crate::ops_workbench::TerminalOpsTelemetryStore>>,
    supervisor_session_override: Arc<RwLock<Option<impulse_ops::SupervisorPermissionPolicy>>>,
    conflict_resolver: Arc<RwLock<crate::agent::coordinator::ConflictResolver>>,
    /// Cross-agent delegation tracker (Phase 1B). Backs the
    /// RegisterDelegation/CompleteDelegation/ListDelegations endpoints.
    delegation_tracker: Arc<RwLock<crate::delegation::DelegationTracker>>,
    /// One cached ImpulseAgent for the daemon session. Agent handlers retain
    /// this async mutex for a complete, bounded logical turn so history,
    /// recommendations, and pane summaries cannot fork under concurrency.
    /// Concurrent agent requests receive typed Busy; unrelated daemon request
    /// groups never acquire it.
    cached_agent: Arc<tokio::sync::Mutex<Option<crate::agent::ImpulseAgent>>>,
    /// Per-run operator capability (ADR-0018). Minted in `start` once the
    /// socket is bound, published as a mode-0600 file beside it while the
    /// daemon listens, and removed on shutdown so a capability never outlives
    /// the run that issued it. It lives behind a `OnceLock` because minting
    /// reads the system CSPRNG and can fail, while `Daemon::new` is infallible;
    /// an empty cell simply means no connection can reach operator class.
    operator_capability: Arc<std::sync::OnceLock<OperatorCapability>>,
    daemon_uid: u32,
    /// Fallbacks taken while constructing the daemon (unreadable config,
    /// external tools not loaded, manifest not refreshed). `start` logs them
    /// once its tracing subscriber exists; a `tracing::warn!` in `new` would
    /// go nowhere, and these used to be dropped silently.
    startup_warnings: Vec<String>,
}

impl Daemon {
    pub fn new(state: SharedState) -> Self {
        let socket_path = state
            .storage()
            .base_path()
            .join("sockets")
            .join(protocol::SOCKET_NAME);
        let project_root = state
            .storage()
            .base_path()
            .parent()
            .unwrap_or_else(|| state.storage().base_path());
        let mut startup_warnings = Vec::new();
        let config_snapshot = state.config_snapshot().unwrap_or_else(|err| {
            startup_warnings.push(format!("could not read config, using defaults: {err:#}"));
            Default::default()
        });
        let external_tools_dir = config_snapshot.resolved_external_tools_dir_from(project_root);
        // One invalid manifest fails the whole directory; the daemon still
        // starts, with the built-in tools only, and says so.
        let tool_registry = crate::tooling::ToolRegistry::with_runtime(
            state.storage().base_path(),
            &external_tools_dir,
        )
        .unwrap_or_else(|err| {
            startup_warnings.push(format!(
                "external tools in {} were not loaded ({err}); serving the built-in tools only",
                external_tools_dir.display()
            ));
            crate::tooling::ToolRegistry::with_defaults()
        });
        if let Err(err) = crate::agent_discovery::write_capabilities_manifest(
            state.storage().base_path(),
            &tool_registry,
        ) {
            startup_warnings.push(format!("failed to refresh capabilities manifest: {err}"));
        }
        let tool_context = crate::handlers::build_remote_tool_context(
            state.storage().base_path(),
            &config_snapshot,
            crate::tooling::ExecutionOrigin::Daemon,
            None,
        );

        // Initialize the global plugin registry so ListPlugins/InvokePlugin work.
        crate::plugin::registry::init_global_registry();

        Self {
            config: DaemonConfig {
                socket_path: socket_path.clone(),
                state,
            },
            shutdown_flag: Arc::new(AtomicBool::new(false)),
            shutdown_notify: Arc::new(Notify::new()),
            tool_registry: Arc::new(tool_registry),
            tool_context,
            terminal_telemetry: Arc::new(RwLock::new(
                crate::ops_workbench::TerminalOpsTelemetryStore::default(),
            )),
            supervisor_session_override: Arc::new(RwLock::new(None)),
            conflict_resolver: Arc::new(RwLock::new(
                crate::agent::coordinator::ConflictResolver::new(),
            )),
            delegation_tracker: Arc::new(RwLock::new(crate::delegation::DelegationTracker::new())),
            cached_agent: Arc::new(tokio::sync::Mutex::new(None)),
            operator_capability: Arc::new(std::sync::OnceLock::new()),
            daemon_uid: actor_provenance::daemon_uid(),
            startup_warnings,
        }
    }

    #[cfg(test)]
    pub fn startup_warnings(&self) -> &[String] {
        &self.startup_warnings
    }

    /// Where this daemon publishes its operator capability.
    pub fn operator_capability_path(&self) -> PathBuf {
        OperatorCapability::path_for_socket(&self.config.socket_path)
    }

    #[cfg(test)]
    pub fn socket_path(&self) -> &PathBuf {
        &self.config.socket_path
    }

    pub async fn start(&self) -> Result<()> {
        // Initialize structured logging for daemon mode.
        // RUST_LOG=impulse_rs=debug for verbose output; default is info.
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("impulse_rs=info")),
            )
            .with_target(false)
            .compact()
            .try_init();
        for warning in &self.startup_warnings {
            tracing::warn!("{warning}");
        }

        let socket_dir = self
            .config
            .socket_path
            .parent()
            .context("Invalid socket path")?;
        tokio::fs::create_dir_all(socket_dir)
            .await
            .context("Failed to create socket directory")?;
        tokio::fs::set_permissions(socket_dir, std::fs::Permissions::from_mode(0o700))
            .await
            .context("Failed to restrict socket directory permissions")?;

        // One daemon per project, enforced by an exclusive lock held for this
        // daemon's lifetime and taken before the liveness check below. The
        // check alone raced: two daemons starting together both found no live
        // socket and both reconciled reservations, and a live daemon whose
        // connect() failed under load had its socket unlinked. The kernel
        // drops the lock when the process exits, so a crash never leaves it.
        let _daemon_lock = acquire_daemon_lock(&socket_dir.join("daemon.lock"))?;

        // Stale socket detection: try connecting to distinguish crash residue from running daemon
        let pid_path = self.config.socket_path.with_extension("pid");
        if self.config.socket_path.exists() {
            let is_alive = tokio::net::UnixStream::connect(&self.config.socket_path)
                .await
                .is_ok();

            if is_alive {
                anyhow::bail!(
                    "Another daemon is already running (socket: {})",
                    self.config.socket_path.display()
                );
            }

            // Socket exists but nobody's listening → stale from crash
            let _ = tokio::fs::remove_file(&self.config.socket_path).await;
            let _ = tokio::fs::remove_file(&pid_path).await;
        }

        // ADR-0025 rule 1: the first daemon start for a project without a
        // minted id creates `.impulse/project.json`. Not fatal: without it the
        // daemon still answers to the folder-name id, as before.
        // Off the async workers: creating it may wait (boundedly) for the
        // project-state lock and runs one bounded `git` probe.
        let identity_state = self.config.state.clone();
        match tokio::task::spawn_blocking(move || identity_state.ensure_project_identity()).await {
            Ok(Ok(identity)) => tracing::info!(
                "Project id {} ({})",
                identity.project_id(),
                identity.label()
            ),
            Ok(Err(error)) => tracing::warn!("Could not create the project identity: {error:#}"),
            Err(error) => tracing::warn!("Could not create the project identity: {error}"),
        }

        // No other daemon serves this project, so reservations still open on
        // disk were left by a run that died before writing its receipt.
        self.config
            .state
            .reconcile_producer_reservations()
            .context("Failed to reconcile interrupted producer reservations")?;

        // Publish the capability BEFORE binding, so that "the socket is
        // connectable" implies "the capability is on disk". Publishing after
        // bind leaves a window in which a client that uses socket readiness as
        // its readiness signal -- which is what every client here does -- reads
        // no capability, silently acts as a non-operator, and is refused.
        //
        // The trade: if bind then fails, a capability file is left for a daemon
        // that never listened. That authenticates nothing (a presentation is
        // compared against a *running* daemon's in-memory value) and the next
        // successful run overwrites it. Two daemons cannot both get here: the
        // lock above stops the second before it reaches the liveness check.
        let capability_path = self.operator_capability_path();
        let capability = OperatorCapability::generate()
            .context("Failed to mint this daemon run's operator capability")?;
        actor_provenance::write_capability_file(&capability_path, &capability)
            .context("Failed to publish daemon operator capability")?;
        // `set` returns Err if the cell is already filled, and that value is
        // simply dropped -- this line prevents nothing on its own. What keeps a
        // second `start` on the same Daemon from publishing a file the
        // connection loop never compares against is the stale-socket liveness
        // check above: a live socket makes `start` bail before it reaches here.
        let _ = self.operator_capability.set(capability);

        let listener =
            UnixListener::bind(&self.config.socket_path).context("Failed to bind socket")?;
        tokio::fs::set_permissions(
            &self.config.socket_path,
            std::fs::Permissions::from_mode(0o600),
        )
        .await
        .context("Failed to restrict daemon socket permissions")?;

        // Write PID file for stale socket detection on next startup
        tokio::fs::write(&pid_path, std::process::id().to_string())
            .await
            .context("Failed to write daemon PID file")?;
        tokio::fs::set_permissions(&pid_path, std::fs::Permissions::from_mode(0o600))
            .await
            .context("Failed to restrict daemon PID file permissions")?;

        println!("Daemon listening on {}", self.config.socket_path.display());

        let blackboard_section = self
            .config
            .state
            .config_snapshot()
            .unwrap_or_default()
            .blackboard;
        let purge_interval = crate::blackboard::BlackboardConfig::from_section(&blackboard_section)
            .unwrap_or_else(|reason| {
                tracing::warn!("{reason}; using the default blackboard purge interval");
                crate::blackboard::BlackboardConfig::default()
            })
            .purge_interval_secs;
        let blackboard_maintenance = spawn_blackboard_maintenance(
            self.config.state.storage().base_path().to_path_buf(),
            std::time::Duration::from_secs(purge_interval),
        );

        loop {
            tokio::select! {
                result = listener.accept() => {
                    match result {
                        Ok((stream, _)) => {
                            let state = self.config.state.clone();
                            let shutdown = self.shutdown_flag.clone();
                            let registry = self.tool_registry.clone();
                            let tool_context = self.tool_context.clone();
                            let terminal_telemetry = self.terminal_telemetry.clone();
                            let supervisor_session_override =
                                self.supervisor_session_override.clone();
                            let conflict_resolver = self.conflict_resolver.clone();
                            let delegation_tracker = self.delegation_tracker.clone();
                            let cached_agent = self.cached_agent.clone();
                            let operator_capability = self.operator_capability.clone();
                            let daemon_uid = self.daemon_uid;
                            tokio::spawn(async move {
                                if let Err(e) = handle_connection(
                                    stream,
                                    ConnectionContext {
                                        state,
                                        shutdown,
                                        registry,
                                        tool_context,
                                        terminal_telemetry,
                                        supervisor_session_override,
                                        conflict_resolver,
                                        delegation_tracker,
                                        cached_agent,
                                        operator_capability,
                                        daemon_uid,
                                    },
                                )
                                .await
                                {
                                    eprintln!("Connection error: {}", e);
                                }
                            });
                        }
                        Err(e) => {
                            // Out of descriptors (EMFILE) fails every accept;
                            // retrying at once spun a core and flooded the log.
                            eprintln!("Accept error: {}", e);
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                        }
                    }
                }
                _ = self.shutdown_notify.notified() => {
                    println!("Shutting down daemon...");
                    break;
                }
            }
        }

        // Best-effort cleanup on the graceful path only. Nothing signals
        // `shutdown_notify` today and there is no signal handler, so in practice
        // a daemon ends by SIGTERM/SIGKILL and this line does not run: the
        // capability file and the socket both survive. That is safe rather than
        // tidy -- a stale token authenticates nothing, because
        // `present_capability` compares against the in-memory capability of the
        // *running* daemon, and the next run overwrites the file with its own.
        // A signal handler that reaches this path is follow-up work, not a
        // correctness gap.
        actor_provenance::remove_capability_file(&capability_path);
        blackboard_maintenance.abort();

        Ok(())
    }
}

/// ADR-0023 blackboard upkeep. The first pass runs at startup: it purges
/// rows that expired while the daemon was down and logs how many live
/// entries a restarted daemon is resuming with. Later passes purge on
/// `interval`. Each pass runs on the blocking pool, because a busy database
/// can hold a SQLite call for up to its busy timeout. A project with no
/// blackboard file is left alone; the daemon never creates one.
fn spawn_blackboard_maintenance(
    impulse_dir: PathBuf,
    interval: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut first = true;
        loop {
            ticker.tick().await;
            let dir = impulse_dir.clone();
            match tokio::task::spawn_blocking(move || crate::blackboard::maintain(&dir)).await {
                Ok(Ok(Some(report))) if first => tracing::info!(
                    purged = report.purged,
                    live = report.live,
                    "blackboard: resuming with live entries"
                ),
                Ok(Ok(Some(report))) if report.purged > 0 => tracing::info!(
                    purged = report.purged,
                    live = report.live,
                    "blackboard: purged expired entries"
                ),
                Ok(Ok(_)) => {}
                Ok(Err(err)) => tracing::warn!("blackboard maintenance failed: {err}"),
                Err(err) => tracing::warn!("blackboard maintenance task failed: {err}"),
            }
            first = false;
        }
    })
}

struct ConnectionContext {
    state: SharedState,
    shutdown: Arc<AtomicBool>,
    registry: Arc<crate::tooling::ToolRegistry>,
    tool_context: crate::tooling::ToolContext,
    terminal_telemetry: Arc<RwLock<crate::ops_workbench::TerminalOpsTelemetryStore>>,
    supervisor_session_override: Arc<RwLock<Option<impulse_ops::SupervisorPermissionPolicy>>>,
    conflict_resolver: Arc<RwLock<crate::agent::coordinator::ConflictResolver>>,
    delegation_tracker: Arc<RwLock<crate::delegation::DelegationTracker>>,
    cached_agent: Arc<tokio::sync::Mutex<Option<crate::agent::ImpulseAgent>>>,
    operator_capability: Arc<std::sync::OnceLock<OperatorCapability>>,
    daemon_uid: u32,
}

async fn handle_connection(
    mut stream: tokio::net::UnixStream,
    context: ConnectionContext,
) -> Result<()> {
    let ConnectionContext {
        state,
        shutdown,
        registry,
        tool_context,
        terminal_telemetry,
        supervisor_session_override,
        conflict_resolver,
        delegation_tracker,
        cached_agent,
        operator_capability,
        daemon_uid,
    } = context;

    // Peer credentials are a property of the connection, read once before the
    // stream is split (splitting borrows it mutably for the rest of the loop).
    let mut provenance = ConnectionProvenance::new(actor_provenance::peer_uid(&stream), daemon_uid);

    let (reader, mut writer) = stream.split();
    let mut reader = BufReader::new(reader);

    loop {
        let line = match read_bounded_line(&mut reader, MAX_REQUEST_SIZE).await? {
            BoundedLine::Eof => break,
            BoundedLine::TooLarge => {
                // The oversized line was never fully buffered (bounded read
                // capped memory at MAX_REQUEST_SIZE + 1 bytes), but the
                // remaining bytes still on the wire for this "line" are of
                // unknown length -- there is no bounded way to skip past
                // them and resynchronize on the next `\n`. Reject this
                // request and close the connection rather than attempt an
                // unbounded drain, matching the size guard's original
                // intent (reject oversized requests) without reintroducing
                // the unbounded-read bug.
                let err_response = DaemonResponse::Error {
                    message: format!("Request too large (max {} bytes)", MAX_REQUEST_SIZE),
                    refusal: Some(impulse_ops::refusal::Refusal::new(
                        impulse_ops::refusal::RefusalCode::InvalidRequest,
                    )),
                };
                let response_json = serde_json::to_string(&err_response)?;
                writer.write_all(response_json.as_bytes()).await?;
                writer.write_all(b"\n").await?;
                writer.flush().await?;
                break;
            }
            BoundedLine::Line(line) => line,
        };

        let request: DaemonRequest = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let response = DaemonResponse::Error {
                    message: format!("Failed to parse request: {}", e),
                    refusal: Some(impulse_ops::refusal::Refusal::new(
                        impulse_ops::refusal::RefusalCode::InvalidRequest,
                    )),
                };
                writer
                    .write_all(serde_json::to_string(&response)?.as_bytes())
                    .await?;
                writer.write_all(b"\n").await?;
                continue;
            }
        };

        let req_type = protocol::request_type_name(&request);
        let start = std::time::Instant::now();

        // Capability presentation mutates connection state, so it is answered
        // here rather than in the stateless dispatcher.
        if let DaemonRequest::PresentOperatorCapability(presentation) = &request {
            let response = match provenance
                .present_capability(&presentation.token, operator_capability.get())
            {
                Ok(class) => {
                    tracing::info!(
                        connection_class = class.as_str(),
                        "connection raised to operator class"
                    );
                    DaemonResponse::Ok {
                        result: serde_json::json!({"connection_class": class.as_str()}),
                    }
                }
                Err(error) => {
                    // The presented token is never logged, only the reason.
                    tracing::warn!(reason = %error, "operator capability presentation rejected");
                    DaemonResponse::Error {
                        message: error.to_string(),
                        refusal: refusal::refusal_of_cause(&error),
                    }
                }
            };
            writer
                .write_all(serde_json::to_string(&response)?.as_bytes())
                .await?;
            writer.write_all(b"\n").await?;
            writer.flush().await?;
            continue;
        }

        let response = handlers::process_request(
            request,
            handlers::ProcessRequestContext {
                state: state.clone(),
                registry: &registry,
                tool_context: &tool_context,
                terminal_telemetry: &terminal_telemetry,
                supervisor_session_override: &supervisor_session_override,
                conflict_resolver: &conflict_resolver,
                delegation_tracker: &delegation_tracker,
                cached_agent: &cached_agent,
                connection_class: provenance.class(),
            },
        )
        .await;
        let elapsed = start.elapsed();
        if elapsed.as_millis() > 100 {
            tracing::warn!(
                request_type = req_type,
                elapsed_ms = elapsed.as_millis() as u64,
                "slow request"
            );
        } else {
            tracing::debug!(
                request_type = req_type,
                elapsed_ms = elapsed.as_millis() as u64,
                "request processed"
            );
        }

        writer
            .write_all(serde_json::to_string(&response)?.as_bytes())
            .await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;

        if shutdown.load(Ordering::SeqCst) {
            break;
        }
    }

    Ok(())
}

#[cfg(test)]
mod bounded_line_tests {
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::task::{Context, Poll};

    use tokio::io::{AsyncBufRead, AsyncRead, ReadBuf};

    use super::{read_bounded_line, BoundedLine};

    #[tokio::test]
    async fn test_read_bounded_line_reads_lines_under_cap_normally() {
        let data = b"hello world\nsecond line\n".to_vec();
        let mut reader = tokio::io::BufReader::new(std::io::Cursor::new(data));

        match read_bounded_line(&mut reader, 1024).await.unwrap() {
            BoundedLine::Line(line) => assert_eq!(line, "hello world"),
            _ => panic!("expected first line to be read normally"),
        }
        match read_bounded_line(&mut reader, 1024).await.unwrap() {
            BoundedLine::Line(line) => assert_eq!(line, "second line"),
            _ => panic!("expected second line to be read normally"),
        }
        match read_bounded_line(&mut reader, 1024).await.unwrap() {
            BoundedLine::Eof => {}
            _ => panic!("expected EOF after both lines consumed"),
        }
    }

    #[tokio::test]
    async fn test_read_bounded_line_accepts_a_line_exactly_at_the_cap() {
        // A line whose payload (excluding the trailing \n) is exactly
        // `max_bytes` long must be accepted, not rejected -- the cap is
        // inclusive.
        let payload = "a".repeat(64);
        let data = format!("{payload}\n").into_bytes();
        let mut reader = tokio::io::BufReader::new(std::io::Cursor::new(data));

        match read_bounded_line(&mut reader, 64).await.unwrap() {
            BoundedLine::Line(line) => assert_eq!(line, payload),
            BoundedLine::TooLarge => {
                panic!("an exactly-at-cap line must be accepted, not rejected")
            }
            BoundedLine::Eof => panic!("expected a line, got EOF"),
        }
    }

    #[tokio::test]
    async fn test_read_bounded_line_rejects_a_line_one_byte_over_the_cap() {
        let payload = "a".repeat(65);
        let data = format!("{payload}\n").into_bytes();
        let mut reader = tokio::io::BufReader::new(std::io::Cursor::new(data));

        let result = read_bounded_line(&mut reader, 64).await.unwrap();
        assert!(matches!(result, BoundedLine::TooLarge));
    }

    /// An `AsyncRead + AsyncBufRead` source that never produces a `\n` and
    /// never reaches EOF -- standing in for an adversarial client sending
    /// gigabytes of non-newline bytes on one connection. Counts every byte
    /// actually consumed through the `poll_fill_buf`/`consume` protocol so
    /// the test can assert `read_bounded_line` only ever pulls a bounded
    /// amount from it, even though the source itself is unbounded.
    struct InfiniteByteSource {
        bytes_consumed: Arc<AtomicUsize>,
        chunk: [u8; 64],
    }

    impl InfiniteByteSource {
        fn new(bytes_consumed: Arc<AtomicUsize>) -> Self {
            Self {
                bytes_consumed,
                chunk: [b'a'; 64],
            }
        }
    }

    impl AsyncRead for InfiniteByteSource {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            // Not exercised by `read_bounded_line` (which only uses the
            // AsyncBufRead half via `read_until`), but required to satisfy
            // `AsyncReadExt::take`'s bound on the wrapped reader.
            let this = self.get_mut();
            let n = buf.remaining().min(this.chunk.len());
            buf.put_slice(&this.chunk[..n]);
            this.bytes_consumed.fetch_add(n, Ordering::SeqCst);
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncBufRead for InfiniteByteSource {
        fn poll_fill_buf(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<&[u8]>> {
            let this = self.get_mut();
            Poll::Ready(Ok(&this.chunk[..]))
        }

        fn consume(self: Pin<&mut Self>, amt: usize) {
            let this = self.get_mut();
            this.bytes_consumed.fetch_add(amt, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn test_read_bounded_line_rejects_oversized_input_without_unbounded_memory_use() {
        let bytes_consumed = Arc::new(AtomicUsize::new(0));
        let mut source = InfiniteByteSource::new(bytes_consumed.clone());
        let max_bytes = 4096;

        let result = read_bounded_line(&mut source, max_bytes).await.unwrap();
        assert!(
            matches!(result, BoundedLine::TooLarge),
            "an infinite non-newline source must be rejected as too-large, not read forever"
        );

        let pulled = bytes_consumed.load(Ordering::SeqCst);
        // Bounded by max_bytes + 1 (the read_bounded_line cap) plus at most
        // one extra chunk's worth of slop from the source's internal
        // fill_buf granularity -- nowhere close to "as much as the source
        // would provide" (which is unbounded).
        assert!(
            pulled <= max_bytes + 1 + 64,
            "expected a bounded number of bytes pulled from an infinite source, got {pulled}"
        );
    }
}

#[cfg(test)]
mod tests;
