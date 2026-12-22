//! Terminal backend — PTY spawn, vt100 parser, and reader thread.
//!
//! Ported from `impulse-rs/src/ui/terminal_pane.rs` with key differences:
//! - Uses `parking_lot::FairMutex` to prevent reader-thread starvation
//! - Exposes `screen_text()` and `scrollback_text()` for context extraction
//! - No TUI (ratatui) dependency — rendering is done by `renderer.rs`

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use parking_lot::{FairMutex, Mutex};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};

pub type OutputCallback = Arc<dyn Fn(&[u8]) + Send + Sync + 'static>;
pub type ExitCallback = Arc<dyn Fn() + Send + Sync + 'static>;

/// How a termination request obtained a confirmed child exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminationOutcome {
    /// The exit was confirmed without a successful kill request.
    AlreadyExited,
    /// The exit was confirmed after a successful kill request.
    KillRequested,
}

#[derive(Default, Clone)]
pub struct TerminalCallbacks {
    pub output: Option<OutputCallback>,
    pub exit: Option<ExitCallback>,
}

/// Default scrollback buffer size.
const DEFAULT_SCROLLBACK_LINES: usize = 10_000;

/// PTY read buffer size (bytes).
const PTY_READ_BUFFER_SIZE: usize = 4096;

/// Smallest terminal, in rows and in columns. vt100 0.15 panics on ordinary
/// escape sequences in a terminal narrower than 3 columns or shorter than 3
/// rows, so the PTY and its parser are never made smaller.
const MIN_TERMINAL_DIMENSION: u16 = 3;

/// How long `kill()` waits for the child to be reaped after killing it.
const KILL_REAP_TIMEOUT: Duration = Duration::from_secs(5);

/// `rows` and `cols` raised to [`MIN_TERMINAL_DIMENSION`].
fn clamp_size(rows: u16, cols: u16) -> (u16, u16) {
    (
        rows.max(MIN_TERMINAL_DIMENSION),
        cols.max(MIN_TERMINAL_DIMENSION),
    )
}

/// Remove every inherited Impulse control-plane variable before a PTY launch.
///
/// `portable_pty::CommandBuilder` starts from the parent process environment.
/// Omitting a key from a launch request therefore does not isolate it: an
/// ordinary pane could otherwise inherit a daemon socket, producer CLI, task,
/// or role identity that belongs to the Desktop process. Explicit launch
/// metadata is overlaid again after this scrub.
/// Strip every inherited `IMPULSE_*` key from a command before the caller
/// overlays the variables a governed pane is *meant* to receive.
///
/// The prefix rule is deliberately an allowlist-by-omission: a launched runtime
/// gets exactly the keys the harness sets afterwards and nothing the harness
/// process happens to be carrying. That is what keeps `IMPULSE_OPERATOR_CAPABILITY`
/// (ADR-0018) out of governed panes — a runtime is never handed the capability
/// that raises a socket connection to operator class, so it cannot approve its
/// own governed task even though it holds `IMPULSE_SOCKET_PATH`. Callers that
/// build the explicit overlay must never add that key back.
fn remove_inherited_impulse_env<I>(command: &mut CommandBuilder, inherited_keys: I)
where
    I: IntoIterator<Item = OsString>,
{
    for key in inherited_impulse_env_keys(inherited_keys) {
        command.env_remove(&key);
    }
}

/// The keys among `inherited_keys` that a launched process must not inherit:
/// every `IMPULSE_*` key, matched without regard to case. Shared by the PTY
/// launch ([`remove_inherited_impulse_env`]) and the runtime adapter's version
/// probe, so both scrub exactly the same set.
pub(crate) fn inherited_impulse_env_keys<I>(inherited_keys: I) -> impl Iterator<Item = OsString>
where
    I: IntoIterator<Item = OsString>,
{
    inherited_keys.into_iter().filter(|key| {
        key.to_string_lossy()
            .get(.."IMPULSE_".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("IMPULSE_"))
    })
}

/// Owns a PTY process and its vt100 parser. The reader thread runs in the
/// background, continuously feeding PTY output into the parser.
pub struct TerminalBackend {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    write_queue: WriteQueue,
    parser: Arc<FairMutex<vt100::Parser>>,
    master: Arc<Mutex<Box<dyn MasterPty + Send>>>,
    output_bytes: Arc<AtomicU64>,
    output_lines: Arc<AtomicU64>,
    alive: Arc<AtomicBool>,
    /// Counts consecutive PTY read errors for diagnostics.
    read_errors: Arc<AtomicU64>,
    _reader_thread: JoinHandle<()>,
    child: Arc<Mutex<Box<dyn Child + Send + Sync>>>,
    cols: AtomicU16,
    rows: AtomicU16,
    /// Scrollback capacity, kept to rebuild the parser after a vt100 panic.
    scrollback: usize,
    command: String,
    working_dir: Option<PathBuf>,
}

/// Owns a child during fallible PTY setup. `portable_pty::Child` does not
/// promise kill-on-drop, so every error after `spawn_command` must explicitly
/// terminate and reap the process before returning control to the harness.
struct SpawnedChildGuard {
    child: Option<Box<dyn Child + Send + Sync>>,
}

impl SpawnedChildGuard {
    fn new(child: Box<dyn Child + Send + Sync>) -> Self {
        Self { child: Some(child) }
    }

    fn into_inner(mut self) -> Box<dyn Child + Send + Sync> {
        self.child
            .take()
            .expect("spawned child guard must own a child until disarmed")
    }
}

impl Drop for SpawnedChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl TerminalBackend {
    /// Spawn a child process in a new PTY.
    ///
    /// # Arguments
    /// * `command` — executable name or path
    /// * `args` — command-line arguments
    /// * `working_dir` — working directory for the child
    /// * `env_vars` — extra environment variables to set
    /// * `rows`, `cols` — initial terminal dimensions, raised to at least 3
    /// * `scrollback` — scrollback buffer lines (default: 10,000)
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        command: &str,
        args: &[String],
        working_dir: Option<&Path>,
        env_vars: &[(&str, String)],
        rows: u16,
        cols: u16,
        scrollback: Option<usize>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::spawn_with_callbacks(
            command,
            args,
            working_dir,
            env_vars,
            rows,
            cols,
            scrollback,
            None,
            None,
        )
    }

    /// Spawn a child process in a new PTY and report raw output/exit events.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_callbacks(
        command: &str,
        args: &[String],
        working_dir: Option<&Path>,
        env_vars: &[(&str, String)],
        rows: u16,
        cols: u16,
        scrollback: Option<usize>,
        output_callback: Option<OutputCallback>,
        exit_callback: Option<ExitCallback>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let (rows, cols) = clamp_size(rows, cols);
        let scrollback = scrollback.unwrap_or(DEFAULT_SCROLLBACK_LINES);
        // portable-pty starts the child in `$HOME` when the requested
        // directory is not an existing directory, with no error, while this
        // backend would keep reporting the requested path. An agent launched
        // for a deleted or unmounted workspace must not run somewhere else.
        if let Some(dir) = working_dir {
            if !dir.is_dir() {
                return Err(format!(
                    "working directory {} does not exist or is not a directory",
                    dir.display()
                )
                .into());
            }
        }

        let pty_system = native_pty_system();
        let pair = pty_system.openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;

        let mut cmd = CommandBuilder::new(command);
        for arg in args {
            cmd.arg(arg);
        }
        if let Some(cwd) = working_dir {
            cmd.cwd(cwd);
        }

        // CommandBuilder inherits the Desktop environment. Remove all Impulse
        // routing/identity first, then add only the values authorized for this
        // specific launch.
        remove_inherited_impulse_env(&mut cmd, std::env::vars_os().map(|(key, _value)| key));
        for (key, value) in env_vars {
            cmd.env(key, value);
        }

        let child = pair.slave.spawn_command(cmd)?;
        let child_guard = SpawnedChildGuard::new(child);
        // Drop the slave side — the child process owns it now.
        drop(pair.slave);

        let reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        // Store the master handle for resize() — try_clone_reader() clones
        // (doesn't consume), take_writer() takes but leaves the handle alive.
        let master: Arc<Mutex<Box<dyn MasterPty + Send>>> = Arc::new(Mutex::new(pair.master));

        let parser = Arc::new(FairMutex::new(vt100::Parser::new(rows, cols, scrollback)));
        let alive = Arc::new(AtomicBool::new(true));
        let output_bytes = Arc::new(AtomicU64::new(0));
        let output_lines = Arc::new(AtomicU64::new(0));
        let read_errors = Arc::new(AtomicU64::new(0));

        // Background thread: read PTY output → feed to vt100 parser.
        let reader_thread = {
            let parser = Arc::clone(&parser);
            let alive = Arc::clone(&alive);
            let output_bytes = Arc::clone(&output_bytes);
            let output_lines = Arc::clone(&output_lines);
            let read_errors = Arc::clone(&read_errors);
            let callbacks = TerminalCallbacks {
                output: output_callback,
                exit: exit_callback,
            };

            std::thread::Builder::new()
                .name(format!("pty-reader-{}", command))
                .spawn(move || {
                    pty_reader_loop(
                        reader,
                        ReaderState {
                            parser,
                            scrollback,
                            alive,
                            output_bytes,
                            output_lines,
                            read_errors,
                        },
                        callbacks,
                    );
                })?
        };

        let writer_arc = Arc::new(Mutex::new(writer));
        let write_queue = WriteQueue::new(Arc::clone(&writer_arc));
        let child = child_guard.into_inner();

        Ok(Self {
            writer: writer_arc,
            write_queue,
            parser,
            master,
            output_bytes,
            output_lines,
            alive,
            read_errors,
            _reader_thread: reader_thread,
            child: Arc::new(Mutex::new(child)),
            cols: AtomicU16::new(cols),
            rows: AtomicU16::new(rows),
            scrollback,
            command: command.to_string(),
            working_dir: working_dir.map(|p| p.to_path_buf()),
        })
    }

    /// Get the full visible screen text (no scrollback).
    pub fn screen_text(&self) -> String {
        let parser = self.parser.lock();
        parser.screen().contents()
    }

    /// Count visible characters on screen (ANSI-stripped by vt100).
    ///
    /// Uses `screen().contents()` which returns only visible text —
    /// no escape sequences, no control chars. Suitable for token estimation.
    pub fn visible_char_count(&self) -> usize {
        let parser = self.parser.lock();
        parser.screen().contents().len()
    }

    /// Get screen text including up to `lines` rows of scrollback, at most one
    /// screen height: vt100 0.15 cannot show more, and a larger offset
    /// underflows inside it (a panic in debug builds).
    pub fn scrollback_text(&self, lines: usize) -> String {
        let mut parser = self.parser.lock();
        let rows = usize::from(parser.screen().size().0);
        parser.set_scrollback(lines.min(rows));
        let text = parser.screen().contents();
        parser.set_scrollback(0);
        text
    }

    /// Write raw bytes to the PTY.
    ///
    /// **Prefer `write_queue().write_user_input()` or `write_queue().write_injection()`**
    /// for proper serialization. Retained for backwards compat during migration.
    pub fn write_input(&self, data: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
        let mut writer = self.writer.lock();
        writer.write_all(data)?;
        writer.flush()?;
        Ok(())
    }

    /// Access the write queue for serialized PTY writes.
    pub fn write_queue(&self) -> &WriteQueue {
        &self.write_queue
    }

    /// Total output bytes received from the PTY since spawn.
    pub fn output_bytes(&self) -> u64 {
        self.output_bytes.load(Ordering::Relaxed)
    }

    /// Total newline-delimited output lines since spawn.
    pub fn output_lines(&self) -> u64 {
        self.output_lines.load(Ordering::Relaxed)
    }

    /// Whether the child process is still alive.
    pub fn is_alive(&self) -> bool {
        // Fast path: check cached flag.
        if !self.alive.load(Ordering::Relaxed) {
            return false;
        }
        // Slow path: poll child process.
        let mut child = self.child.lock();
        match child.try_wait() {
            Ok(Some(_)) => {
                self.alive.store(false, Ordering::Relaxed);
                false
            }
            Ok(None) => true,
            Err(error) => {
                log::error!(
                    "failed to poll PTY child for '{}'; retaining last live state: {}",
                    self.command,
                    error
                );
                true
            }
        }
    }

    /// Current terminal dimensions.
    pub fn size(&self) -> (u16, u16) {
        (
            self.cols.load(Ordering::Relaxed),
            self.rows.load(Ordering::Relaxed),
        )
    }

    /// Resize the PTY and update the parser dimensions.
    ///
    /// Locks the parser FIRST to block the reader thread, then resizes the PTY
    /// master and updates parser dimensions atomically. Without this ordering,
    /// the reader could process output formatted for the new PTY size while the
    /// parser still has the old dimensions, causing text wrapping corruption.
    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), Box<dyn std::error::Error>> {
        let (rows, cols) = clamp_size(rows, cols);
        // Lock parser first — blocks reader thread during the resize window.
        let mut parser = self.parser.lock();

        // Resize the PTY master (sends SIGWINCH to child process).
        {
            let master = self.master.lock();
            master.resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })?;
        }

        // Update parser dimensions while still holding the lock. vt100 0.15
        // can panic here on some screen states; a fresh screen at the new
        // size is better than a parser left half-resized.
        let resized = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            parser.set_size(rows, cols);
        }));
        if resized.is_err() {
            log::warn!(
                "terminal parser for '{}' panicked while resizing; starting a fresh screen",
                self.command
            );
            *parser = vt100::Parser::new(rows, cols, self.scrollback);
        }

        self.cols.store(cols, Ordering::Relaxed);
        self.rows.store(rows, Ordering::Relaxed);
        Ok(())
    }

    /// Lock the parser and call `f` with it. Used by the renderer.
    pub fn with_parser<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&vt100::Parser) -> R,
    {
        let parser = self.parser.lock();
        f(&parser)
    }

    /// Lock the parser mutably (e.g., for scrollback adjustment).
    pub fn with_parser_mut<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut vt100::Parser) -> R,
    {
        let mut parser = self.parser.lock();
        f(&mut parser)
    }

    /// Terminate and reap the child process.
    ///
    /// The backend is marked dead only after `try_wait` confirms a terminal
    /// process state. Kill failures for a still-running process are returned
    /// to the caller so lifecycle truth cannot claim an exit that did not
    /// happen. Reaping waits at most five seconds: a killed child can be stuck
    /// exiting while its terminal output is not being drained, and waiting
    /// without a limit used to block the caller forever.
    pub fn kill(&self) -> Result<(), Box<dyn std::error::Error>> {
        self.kill_within(KILL_REAP_TIMEOUT)
    }

    /// Terminate and reap using the same bound as [`Self::kill`], and report
    /// whether a kill was requested before the exit was confirmed.
    pub fn terminate(&self) -> Result<TerminationOutcome, Box<dyn std::error::Error>> {
        self.terminate_within(KILL_REAP_TIMEOUT)
    }

    /// [`Self::kill`] with an explicit reaping deadline; the test seam. The
    /// child lock is taken for each poll, not held while waiting, so
    /// `is_alive()` from a UI thread does not stall for the whole deadline.
    pub fn kill_within(&self, timeout: Duration) -> Result<(), Box<dyn std::error::Error>> {
        self.terminate_within(timeout).map(|_| ())
    }

    fn terminate_within(
        &self,
        timeout: Duration,
    ) -> Result<TerminationOutcome, Box<dyn std::error::Error>> {
        {
            let mut child = self.child.lock();
            if child.try_wait()?.is_some() {
                self.alive.store(false, Ordering::Relaxed);
                return Ok(TerminationOutcome::AlreadyExited);
            }
            if let Err(kill_error) = child.kill() {
                // The child may have exited between `try_wait` and `kill`.
                // Confirm that race before treating the kill error as a live
                // orphan.
                if child.try_wait()?.is_some() {
                    self.alive.store(false, Ordering::Relaxed);
                    return Ok(TerminationOutcome::AlreadyExited);
                }
                self.alive.store(true, Ordering::Relaxed);
                return Err(Box::new(kill_error));
            }
        }
        let deadline = Instant::now() + timeout;
        loop {
            if self.child.lock().try_wait()?.is_some() {
                self.alive.store(false, Ordering::Relaxed);
                return Ok(TerminationOutcome::KillRequested);
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "'{}' was killed but had not exited after {} ms",
                    self.command,
                    timeout.as_millis()
                )
                .into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The child's OS process id, when the platform reports one. Surfaced so
    /// an operator can act on a process whose termination was not confirmed.
    pub fn process_id(&self) -> Option<u32> {
        self.child.lock().process_id()
    }

    /// The child's exit status once it has exited and been reaped, polling
    /// without blocking. Repeated calls after the exit return the same status.
    pub fn try_exit_status(&self) -> std::io::Result<Option<portable_pty::ExitStatus>> {
        let status = self.child.lock().try_wait()?;
        if status.is_some() {
            self.alive.store(false, Ordering::Relaxed);
        }
        Ok(status)
    }

    /// Send `signal` to the child's process group, unless the child has
    /// already exited. Returns `Ok(false)` when it had exited (nothing was
    /// sent) and `Ok(true)` when the signal was, or may have been, delivered
    /// (an `EPERM` from the group signal counts as possibly delivered, and
    /// any other failure falls back to signalling the child alone); a caller
    /// confirms the effect by waiting for the exit.
    ///
    /// Only the child's process group is signalled. A process the child
    /// started in another group or session (one that called `setsid` or
    /// `setpgid`, as daemons do) is not.
    ///
    /// portable-pty starts the child with `setsid`, so its process group id is
    /// its pid and the group holds the child and whatever it started in the
    /// terminal. The check and the signal happen under the child lock, which
    /// every reap also takes, so the pid cannot be reaped and reused between
    /// them.
    #[cfg(unix)]
    pub fn signal_process_group(&self, signal: i32) -> std::io::Result<bool> {
        let mut child = self.child.lock();
        if child.try_wait()?.is_some() {
            self.alive.store(false, Ordering::Relaxed);
            return Ok(false);
        }
        let pgid = child
            .process_id()
            .and_then(|pid| i32::try_from(pid).ok())
            // `kill(0, ..)` and `kill(-1, ..)` would reach this process's own
            // group or every process the user owns.
            .filter(|pgid| *pgid > 1)
            .ok_or_else(|| {
                std::io::Error::other(format!(
                    "'{}' has no process id that can be signalled",
                    self.command
                ))
            })?;
        let delivered = deliver_group_signal(
            // SAFETY: plain syscall; `-pgid` names only the child's own
            // process group (see above), and `pgid > 1` was checked.
            || errno_result(unsafe { libc::kill(-pgid, signal) }),
            // SAFETY: plain syscall; `pgid` is the child's pid, which cannot
            // be reaped and reused while the child lock is held.
            || errno_result(unsafe { libc::kill(pgid, signal) }),
        );
        let Err(error) = delivered else {
            return Ok(true);
        };
        // The child may have exited between the check and the signal.
        if child.try_wait()?.is_some() {
            self.alive.store(false, Ordering::Relaxed);
            return Ok(false);
        }
        Err(error)
    }

    /// The command that was spawned.
    pub fn command(&self) -> &str {
        &self.command
    }

    /// The working directory.
    pub fn working_dir(&self) -> Option<&Path> {
        self.working_dir.as_deref()
    }

    /// How many rows the view can scroll back: the history above the screen,
    /// but at most one screen height, which is as far as vt100 0.15 can show.
    /// This used to return the current scroll offset, usually zero, so the
    /// view could not scroll at all.
    pub fn scrollback_len(&self) -> usize {
        let mut parser = self.parser.lock();
        let offset = parser.screen().scrollback();
        parser.set_scrollback(usize::MAX);
        let available = parser.screen().scrollback();
        parser.set_scrollback(offset);
        available.min(usize::from(parser.screen().size().0))
    }

    /// Number of visible rows in the terminal.
    pub fn visible_rows(&self) -> usize {
        self.rows.load(Ordering::Relaxed) as usize
    }

    /// Check if there's been new output since a given byte count.
    pub fn has_new_output_since(&self, previous_bytes: u64) -> bool {
        self.output_bytes.load(Ordering::Relaxed) > previous_bytes
    }

    /// Total count of PTY read errors encountered since spawn.
    /// A non-zero value after the terminal is dead indicates the PTY broke unexpectedly.
    pub fn read_error_count(&self) -> u64 {
        self.read_errors.load(Ordering::Relaxed)
    }
}

impl Drop for TerminalBackend {
    fn drop(&mut self) {
        if let Err(error) = self.kill() {
            log::error!(
                "failed to terminate and reap PTY child for '{}': {}",
                self.command,
                error
            );
        }
    }
}

// ---------------------------------------------------------------------------
// WriteQueue — serialized PTY writes
// ---------------------------------------------------------------------------

/// Minimum quiet period (ms) after user input before injection is allowed.
const INJECTION_QUIET_MS: u64 = 500;

/// Serializes all writes to the PTY, preventing message-level interleaving
/// between user input, context injection, and lifecycle writes.
///
/// All code paths that write to the PTY must go through this queue.
/// `write_user_input()` always succeeds and records a timestamp.
/// `write_injection()` is skipped if user input occurred recently.
///
/// Cloning shares the same writer and timestamp, so a caller can take a
/// handle out from under a lock and write after releasing it.
#[derive(Clone)]
pub struct WriteQueue {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    /// Epoch millis of the last user input write.
    last_user_input: Arc<AtomicU64>,
}

impl WriteQueue {
    /// Create a new WriteQueue wrapping the given PTY writer.
    pub fn new(writer: Arc<Mutex<Box<dyn Write + Send>>>) -> Self {
        Self {
            writer,
            last_user_input: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Write user keyboard/paste input — always succeeds, updates last-input timestamp.
    pub fn write_user_input(&self, data: &[u8]) -> Result<(), Box<dyn std::error::Error>> {
        let mut writer = self.writer.lock();
        writer.write_all(data)?;
        writer.flush()?;
        let now = epoch_millis();
        self.last_user_input.store(now, Ordering::Relaxed);
        Ok(())
    }

    /// Write injected context — skipped if user typed within INJECTION_QUIET_MS.
    /// Writes the entire buffer in a single lock acquisition to prevent interleaving.
    /// Returns `true` if the write happened, `false` if skipped.
    pub fn write_injection(&self, data: &[u8]) -> Result<bool, Box<dyn std::error::Error>> {
        // The quiet check runs under the writer lock. Checked before it, a
        // user write blocked on a child that is not reading could let the
        // quiet period lapse, and the injection would then take the lock
        // between two slices of one paste (impulse-desktop writes pastes in
        // slices). Every user write stamps the time before releasing the
        // lock, so here the stamp is always current.
        let mut writer = self.writer.lock();
        let now = epoch_millis();
        let last = self.last_user_input.load(Ordering::Relaxed);
        if now.saturating_sub(last) < INJECTION_QUIET_MS {
            return Ok(false);
        }
        writer.write_all(data)?;
        writer.flush()?;
        Ok(true)
    }
}

fn epoch_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Marks the terminal dead and runs the exit callback when the reader thread
/// ends, however it ends: end of output, a read error, or a panic.
struct ReaderExit {
    alive: Arc<AtomicBool>,
    exit: Option<ExitCallback>,
}

impl Drop for ReaderExit {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
        if let Some(callback) = self.exit.take() {
            // A panicking callback must not abort the process while this
            // thread is already unwinding.
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback())).is_err() {
                log::error!("PTY exit callback panicked");
            }
        }
    }
}

/// What the reader thread updates as output arrives.
struct ReaderState {
    parser: Arc<FairMutex<vt100::Parser>>,
    /// Scrollback capacity, to rebuild the parser after a vt100 panic.
    scrollback: usize,
    alive: Arc<AtomicBool>,
    output_bytes: Arc<AtomicU64>,
    output_lines: Arc<AtomicU64>,
    read_errors: Arc<AtomicU64>,
}

/// `Ok` for a syscall that returned 0, else the `errno` it left.
#[cfg(unix)]
fn errno_result(returned: libc::c_int) -> std::io::Result<()> {
    if returned == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Signal a process group, falling back to the group leader alone.
///
/// `EPERM` from the group signal counts as possibly delivered: macOS fails
/// `kill(-pgid, ..)` with `EPERM` when any member of the group cannot be
/// signalled, even though the members that can be may have been. The caller
/// then waits for the exit and escalates as usual. Any other failure means
/// the group signal reached nobody (for example `ESRCH` when the child has
/// left its group), so the child itself is signalled.
#[cfg(unix)]
fn deliver_group_signal(
    signal_group: impl FnOnce() -> std::io::Result<()>,
    signal_child: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    match signal_group() {
        Ok(()) => Ok(()),
        Err(error) if error.raw_os_error() == Some(libc::EPERM) => Ok(()),
        Err(group_error) => signal_child().map_err(|child_error| {
            std::io::Error::new(
                child_error.kind(),
                format!(
                    "signalling the process group failed ({group_error}), \
                     and so did signalling the child ({child_error})"
                ),
            )
        }),
    }
}

/// Background reader thread — reads PTY output and feeds it to the vt100 parser.
///
/// The thread keeps draining the PTY whatever the output does: a panic in
/// vt100 (it panics on some screen states, such as a wide character cut by a
/// resize) gets a fresh screen at the same size, and a panicking output
/// callback is logged. A reader that stopped left the child unable to finish
/// exiting, so the exit callback never ran and `kill()` waited forever.
fn pty_reader_loop(
    mut reader: Box<dyn Read + Send>,
    state: ReaderState,
    callbacks: TerminalCallbacks,
) {
    let ReaderState {
        parser,
        scrollback,
        alive,
        output_bytes,
        output_lines,
        read_errors,
    } = state;
    let _exit = ReaderExit {
        alive,
        exit: callbacks.exit,
    };
    let mut buf = [0u8; PTY_READ_BUFFER_SIZE];
    loop {
        match reader.read(&mut buf) {
            // EOF — child closed its end.
            Ok(0) => break,
            Ok(n) => {
                output_bytes.fetch_add(n as u64, Ordering::Relaxed);
                if let Some(callback) = &callbacks.output {
                    let delivered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        callback(&buf[..n]);
                    }));
                    if delivered.is_err() {
                        log::error!(
                            "PTY output callback panicked on '{}'",
                            std::thread::current().name().unwrap_or("?")
                        );
                    }
                }

                let newlines = buf[..n].iter().filter(|&&b| b == b'\n').count();
                if newlines > 0 {
                    output_lines.fetch_add(newlines as u64, Ordering::Relaxed);
                }

                let mut parser = parser.lock();
                let processed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    parser.process(&buf[..n]);
                }));
                if processed.is_err() {
                    let (rows, cols) = parser.screen().size();
                    log::warn!(
                        "terminal parser panicked on output from '{}'; starting a fresh screen",
                        std::thread::current().name().unwrap_or("?")
                    );
                    *parser = vt100::Parser::new(rows, cols, scrollback);
                }
            }
            Err(e) => {
                read_errors.fetch_add(1, Ordering::Relaxed);
                log::error!(
                    "PTY read error on '{}': {} — marking terminal as dead",
                    std::thread::current().name().unwrap_or("?"),
                    e
                );
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shared buffer helper for testing WriteQueue without a real PTY.
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn test_write_queue() -> (WriteQueue, Arc<Mutex<Vec<u8>>>) {
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let writer: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(SharedBuf(Arc::clone(&buf)))));
        (WriteQueue::new(writer), buf)
    }

    #[test]
    fn test_write_queue_user_input_succeeds() {
        let (wq, buf) = test_write_queue();
        wq.write_user_input(b"hello").unwrap();
        assert_eq!(&*buf.lock(), b"hello");
    }

    #[test]
    fn test_write_queue_user_input_multiple_writes() {
        let (wq, buf) = test_write_queue();
        wq.write_user_input(b"abc").unwrap();
        wq.write_user_input(b"def").unwrap();
        assert_eq!(&*buf.lock(), b"abcdef");
    }

    #[test]
    fn test_write_queue_injection_blocked_after_input() {
        let (wq, buf) = test_write_queue();
        // Simulate recent user input.
        wq.write_user_input(b"x").unwrap();
        // Injection should be blocked (within 500ms).
        let injected = wq.write_injection(b"context").unwrap();
        assert!(
            !injected,
            "injection should be blocked right after user input"
        );
        // Only user input should be in the buffer.
        assert_eq!(&*buf.lock(), b"x");
    }

    /// A user write that blocks (the child is not reading) holds the lock
    /// past the quiet period. An injection that started waiting meanwhile
    /// must still see the write that just finished, not the stale stamp from
    /// before it, or it lands between two slices of one paste.
    #[test]
    fn test_write_queue_injection_waiting_on_a_slow_user_write_is_skipped() {
        struct SlowBuf(Arc<Mutex<Vec<u8>>>);
        impl Write for SlowBuf {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                std::thread::sleep(std::time::Duration::from_millis(300));
                self.0.lock().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
        let writer: Arc<Mutex<Box<dyn Write + Send>>> =
            Arc::new(Mutex::new(Box::new(SlowBuf(Arc::clone(&buf)))));
        let wq = WriteQueue::new(writer);
        // No earlier user input: the stamp is 0, so a check made before the
        // lock would pass and the injection would be written.
        let user = {
            let wq = wq.clone();
            std::thread::spawn(move || wq.write_user_input(b"paste-slice").unwrap())
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        let injected = wq.write_injection(b"context").unwrap();
        user.join().unwrap();
        assert!(
            !injected,
            "an injection must not follow a user write it waited on"
        );
        assert_eq!(&*buf.lock(), b"paste-slice");
    }

    #[test]
    fn test_write_queue_injection_succeeds_when_idle() {
        let (wq, buf) = test_write_queue();
        // No user input — last_user_input is 0, so the gap is huge.
        let injected = wq.write_injection(b"context").unwrap();
        assert!(
            injected,
            "injection should succeed when no recent user input"
        );
        assert_eq!(&*buf.lock(), b"context");
    }

    #[test]
    fn test_write_queue_injection_atomic_write() {
        let (wq, buf) = test_write_queue();
        // Write a multi-part injection (simulating bracketed paste).
        let paste = b"\x1b[200~injected content\x1b[201~";
        let injected = wq.write_injection(paste).unwrap();
        assert!(injected);
        assert_eq!(&*buf.lock(), paste.as_slice());
    }

    #[test]
    fn test_epoch_millis_nonzero() {
        let ms = epoch_millis();
        assert!(ms > 0, "epoch millis should be nonzero");
    }

    #[test]
    fn test_write_queue_user_input_updates_timestamp() {
        let (wq, _buf) = test_write_queue();
        let before = wq.last_user_input.load(Ordering::Relaxed);
        assert_eq!(before, 0, "initial timestamp should be 0");
        wq.write_user_input(b"x").unwrap();
        let after = wq.last_user_input.load(Ordering::Relaxed);
        assert!(after > 0, "timestamp should be updated after user input");
    }

    #[test]
    fn test_write_queue_injection_does_not_update_timestamp() {
        let (wq, _buf) = test_write_queue();
        wq.write_injection(b"ctx").unwrap();
        let ts = wq.last_user_input.load(Ordering::Relaxed);
        assert_eq!(ts, 0, "injection should not update user input timestamp");
    }

    #[test]
    fn test_write_queue_concurrent_user_writes_no_interleave() {
        let (wq, buf) = test_write_queue();
        let wq = Arc::new(wq);

        let mut handles = Vec::new();
        for i in 0..10 {
            let wq = Arc::clone(&wq);
            let msg = format!("msg{:02}", i);
            handles.push(std::thread::spawn(move || {
                wq.write_user_input(msg.as_bytes()).unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let data = buf.lock().clone();
        // All 10 messages should be present (each is 5 bytes "msgNN").
        assert_eq!(data.len(), 50, "all 10 messages should be written");
        // Each "msg" prefix should appear exactly 10 times (no byte interleaving).
        let as_str = String::from_utf8(data).unwrap();
        assert_eq!(
            as_str.matches("msg").count(),
            10,
            "no message should be interleaved"
        );
    }

    #[cfg(unix)]
    #[test]
    fn group_signal_eperm_counts_as_possibly_delivered_and_other_failures_signal_the_child() {
        use std::cell::Cell;
        let errno =
            |code: i32| -> std::io::Result<()> { Err(std::io::Error::from_raw_os_error(code)) };

        let child_signalled = Cell::new(false);
        let signal_child = || {
            child_signalled.set(true);
            Ok(())
        };
        assert!(deliver_group_signal(|| Ok(()), signal_child).is_ok());
        assert!(!child_signalled.get(), "a delivered group signal is enough");

        assert!(deliver_group_signal(|| errno(libc::EPERM), signal_child).is_ok());
        assert!(
            !child_signalled.get(),
            "EPERM may have reached the group; the child is not signalled twice"
        );

        for code in [libc::ESRCH, libc::EINVAL] {
            child_signalled.set(false);
            assert!(deliver_group_signal(|| errno(code), signal_child).is_ok());
            assert!(
                child_signalled.get(),
                "errno {code} falls back to the child"
            );
        }

        let both = deliver_group_signal(|| errno(libc::ESRCH), || errno(libc::ESRCH))
            .expect_err("both signals failed");
        assert_eq!(both.raw_os_error(), None);
        assert!(both.to_string().contains("process group"), "{both}");
    }

    #[test]
    fn inherited_impulse_environment_is_removed_before_explicit_overlay() {
        let mut command = CommandBuilder::new("true");
        command.env("IMPULSE_SOCKET_PATH", "/tmp/parent.sock");
        command.env("impulse_control_cli", "/tmp/parent-cli");
        command.env("PATH", "/usr/bin");

        remove_inherited_impulse_env(
            &mut command,
            [
                OsString::from("IMPULSE_SOCKET_PATH"),
                OsString::from("impulse_control_cli"),
                OsString::from("PATH"),
            ],
        );

        assert!(command.get_env("IMPULSE_SOCKET_PATH").is_none());
        assert!(command.get_env("IMPULSE_CONTROL_CLI").is_none());
        assert_eq!(
            command.get_env("PATH"),
            Some(std::ffi::OsStr::new("/usr/bin"))
        );

        command.env("IMPULSE_SOCKET_PATH", "/tmp/profiled.sock");
        assert_eq!(
            command.get_env("IMPULSE_SOCKET_PATH"),
            Some(std::ffi::OsStr::new("/tmp/profiled.sock"))
        );
    }

    #[test]
    fn operator_capability_never_reaches_a_spawned_pane() {
        // ADR-0018: a governed pane holds IMPULSE_SOCKET_PATH but must never
        // hold the capability that would let it approve its own task.
        let mut command = CommandBuilder::new("true");
        command.env("IMPULSE_OPERATOR_CAPABILITY", "a".repeat(64));
        command.env("impulse_operator_capability", "b".repeat(64));
        command.env("IMPULSE_SOCKET_PATH", "/tmp/parent.sock");

        remove_inherited_impulse_env(
            &mut command,
            [
                OsString::from("IMPULSE_OPERATOR_CAPABILITY"),
                OsString::from("impulse_operator_capability"),
                OsString::from("IMPULSE_SOCKET_PATH"),
            ],
        );

        assert!(
            command.get_env("IMPULSE_OPERATOR_CAPABILITY").is_none(),
            "the operator capability must not survive into a governed pane"
        );

        // The explicit governed overlay re-adds the socket path and nothing else.
        command.env("IMPULSE_SOCKET_PATH", "/tmp/profiled.sock");
        assert_eq!(
            command.get_env("IMPULSE_SOCKET_PATH"),
            Some(std::ffi::OsStr::new("/tmp/profiled.sock"))
        );
        assert!(command.get_env("IMPULSE_OPERATOR_CAPABILITY").is_none());
    }
}
