//! Async client for daemon IPC.
//!
//! Wraps [`tokio::net::UnixStream`] with JSON-line protocol to communicate
//! with the Impulse daemon. Provides typed methods for session lifecycle,
//! file tracking, conflict detection, chat, and agent assist.

use anyhow::{anyhow, Context, Result};
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use crate::daemon::actor_provenance::OperatorCapability;
use crate::daemon::{
    read_bounded_line, BoundedLine, DaemonRequest, DaemonResponse, MAX_REQUEST_SIZE,
};

/// How long to wait for a daemon response before giving up. Generous enough for
/// slow LLM-backed handlers (the daemon's own LLM calls cap at ~120s) but
/// bounded so a hung/deadlocked daemon can't hang the CLI indefinitely.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(180);
const GOVERNED_VERIFICATION_RESPONSE_TIMEOUT: Duration = Duration::from_secs(21 * 60);
const ACKNOWLEDGED_REQUEST_ATTEMPTS: usize = 2;

/// Most of one daemon response read. Larger than the daemon's own request
/// cap, since listings and governed snapshots come back bigger than any
/// request, but bounded so a misbehaving peer can't grow the client's
/// memory without limit.
const MAX_RESPONSE_SIZE: usize = 64 * 1024 * 1024;

/// The daemon did not answer within the caller's budget. It may be hung, or
/// still working on the request, so the request is not sent again.
#[derive(Debug)]
struct DaemonTimedOut {
    timeout: Duration,
}

impl std::fmt::Display for DaemonTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Daemon did not respond within {}s (it may be hung, or still working on the request)",
            self.timeout.as_secs()
        )
    }
}

impl std::error::Error for DaemonTimedOut {}

/// Write one JSON-line request and read exactly one JSON-line response.
///
/// Shared by the capability handshake and the request itself so both use the
/// same framing. The caller bounds the whole exchange in time; the response
/// is bounded in size by `max_response` ([`MAX_RESPONSE_SIZE`] outside
/// tests), and a request over the daemon's [`MAX_REQUEST_SIZE`] is refused
/// here, where the daemon would close the connection while the client was
/// still writing and leave only a broken pipe to report.
async fn exchange_line<W, R>(
    writer: &mut W,
    reader: &mut R,
    request: &DaemonRequest,
    max_response: usize,
) -> Result<DaemonResponse>
where
    W: tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncBufRead + Unpin,
{
    let request_json =
        serde_json::to_string(request).context("Failed to serialize daemon request")?;
    if request_json.len() > MAX_REQUEST_SIZE {
        anyhow::bail!(
            "The request is {} bytes; the daemon accepts at most {MAX_REQUEST_SIZE} bytes per request",
            request_json.len()
        );
    }
    writer
        .write_all(request_json.as_bytes())
        .await
        .context("Failed to write request to daemon socket")?;
    writer
        .write_all(b"\n")
        .await
        .context("Failed to write newline delimiter to daemon socket")?;
    writer
        .flush()
        .await
        .context("Failed to flush daemon socket")?;

    match read_bounded_line(reader, max_response)
        .await
        .context("Failed to read response from daemon socket")?
    {
        BoundedLine::Line(line) => {
            serde_json::from_str(&line).context("Failed to parse daemon response")
        }
        BoundedLine::Eof => anyhow::bail!("The daemon closed the connection without a response"),
        BoundedLine::TooLarge => {
            anyhow::bail!("The daemon's response was longer than {max_response} bytes")
        }
    }
}

/// How long to wait for the daemon's version after it refused an unknown
/// request, before showing its parse error as it came.
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Whether the daemon's error says it has no request type named `request_type`.
///
/// The daemon answers a line it cannot parse with
/// `Failed to parse request: <serde error>`, and serde names an unknown tag as
/// ``unknown variant `Name` ``.
fn is_unknown_request(message: &str, request_type: &str) -> bool {
    message.starts_with("Failed to parse request:")
        && message.contains(&format!("unknown variant `{request_type}`"))
}

/// Explain an unknown request as a version mismatch, or `None` when the
/// daemon reports this client's own version (then the parse error is
/// something else and is shown as it came).
fn version_mismatch_message(request_type: &str, daemon_version: Option<u64>) -> Option<String> {
    let ours = u64::from(crate::daemon::PROTOCOL_VERSION);
    let theirs = match daemon_version {
        Some(version) if version == ours => return None,
        Some(version) => format!("protocol v{version}"),
        None => "an older protocol that does not report its version".to_string(),
    };
    let restart = if daemon_version.is_some_and(|version| version > ours) {
        "Update this impulse-rs binary to match the running daemon."
    } else {
        "Restart the daemon from this build: `impulse-rs daemon --stop`, then `impulse-rs daemon`."
    };
    Some(format!(
        "The running daemon speaks {theirs} and does not know `{request_type}`, \
         which this impulse-rs (protocol v{ours}) sends. {restart}"
    ))
}

/// Message shown when a capability was found but the daemon refused it.
///
/// Named as a downgrade rather than a bare failure: the caller keeps working,
/// but at a lower provenance than it asked for, and any operator decision it
/// records will read `declared`.
fn capability_refusal_warning(reason: &str) -> String {
    format!(
        "warning: the daemon refused this operator capability ({reason}); \
         continuing as a non-operator connection, so governed operator \
         mutations will be rejected and any decision recorded through another \
         path carries declared, not authenticated, provenance"
    )
}

/// The error for a daemon `Error` response, displaying exactly `text`.
///
/// When the daemon attached a typed refusal (protocol v13, ADR-0025 rule 16)
/// the error is an [`impulse_ops::refusal::RefusalError`], so a caller can
/// match on the code with `error.downcast_ref::<RefusalError>()` instead of
/// parsing the text. Without one it is the plain message error it always was.
fn daemon_error(text: String, refusal: Option<impulse_ops::refusal::Refusal>) -> anyhow::Error {
    match refusal {
        Some(refusal) => anyhow::Error::new(impulse_ops::refusal::RefusalError::new(refusal, text)),
        None => anyhow!(text),
    }
}

fn daemon_busy_error(
    resource: impulse_ops::DaemonBusyResource,
    retry_after_ms: u64,
) -> anyhow::Error {
    let resource = match resource {
        impulse_ops::DaemonBusyResource::AgentTurn => "agent turn",
    };
    anyhow!("Daemon {resource} is busy; retry after at least {retry_after_ms}ms")
}

/// What a daemon-owned producer request came back with.
///
/// A staged-configuration refusal (ADR-0019 rule 13) is a successful response
/// carrying a typed reason, not an error: the producer declined to run Git in a
/// staged worktree whose pinned configuration drifted, nothing was recorded,
/// and the remedy is a specific operator action.
#[derive(Debug, Clone)]
pub enum GovernedProducerOutcome<T> {
    Recorded(T),
    // Boxed: the refusal acknowledgement carries a whole flattened
    // `GovernedTaskRun` (~824 bytes) while the recorded variant is often much
    // smaller, and it is the rare branch. Without the box every caller pays the
    // larger size on the common path.
    StagedConfigRefused(Box<impulse_ops::governed_wiring::GovernedStagedConfigRefusalAck>),
}

impl<T> GovernedProducerOutcome<T> {
    /// The recorded value, or an error naming the refusal and its remedy.
    ///
    /// For callers that genuinely have nothing to do with a refusal beyond
    /// reporting it.
    pub fn into_recorded(self, operation: &str) -> Result<T> {
        match self {
            Self::Recorded(value) => Ok(value),
            Self::StagedConfigRefused(refusal) => anyhow::bail!(
                "{operation} refused: {} — {}",
                refusal.reason,
                refusal.remedy
            ),
        }
    }
}

pub struct DaemonClient {
    socket_path: PathBuf,
}

impl DaemonClient {
    pub fn new(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    pub fn default_path() -> Self {
        Self::new(PathBuf::from(".impulse/sockets/impulse.sock"))
    }

    pub async fn connect(&self) -> Result<UnixStream> {
        UnixStream::connect(&self.socket_path)
            .await
            .context(format!(
                "Failed to connect to socket: {}",
                self.socket_path.display()
            ))
    }

    /// Where this client looks for the daemon run's operator capability
    /// (ADR-0018): beside the socket, as the daemon publishes it.
    pub fn operator_capability_path(&self) -> PathBuf {
        OperatorCapability::path_for_socket(&self.socket_path)
    }

    /// Resolve a capability token for this client, preferring an explicit
    /// environment override over the file the daemon publishes.
    ///
    /// Returns `None` when no capability is reachable — a launched governed
    /// pane, whose environment is scrubbed of every `IMPULSE_*` key, is exactly
    /// that case. The request is still sent, so the caller sees the daemon's
    /// typed unauthorized error rather than a client-side guess.
    fn operator_capability(&self) -> Option<OperatorCapability> {
        OperatorCapability::resolve_for_socket(&self.socket_path)
    }

    /// Whether the daemon will refuse `request` from a non-operator connection.
    ///
    /// Deliberately coarse: every governed mutation presents the capability
    /// rather than the client re-deriving which mutations need it (that answer
    /// depends on the task's verification profile, which only the daemon
    /// holds). Other request groups skip the extra round trip entirely.
    fn requires_operator_class(request: &DaemonRequest) -> bool {
        matches!(
            request,
            DaemonRequest::MutateGovernedTask { .. }
                // ADR-0019 (protocol v9): promotion makes a Builder's work
                // canonical and discard destroys work, so both are refused off
                // a non-operator connection. Registration is included because a
                // staged world scope materializes a daemon-owned worktree
                // during registration and is operator-initiated; a
                // non-staged registration presents the capability harmlessly
                // rather than making this client re-derive a scope the daemon
                // owns.
                | DaemonRequest::RegisterGovernedTask { .. }
                | DaemonRequest::PromoteGovernedOutcome { .. }
                | DaemonRequest::DiscardGovernedStagedWorktree { .. }
                // ADR-0020 (protocol v10): a promotion writes durable project
                // memory, so the decision is refused off a non-operator
                // connection. Listing the queue is a read and skips this.
                | DaemonRequest::DecideMemoryCandidate { .. }
        ) || matches!(
            request,
            // A supervisor permission change is operator-only (ADR-0018).
            DaemonRequest::RunSupervisorAction { action } if action.changes_permissions()
        )
    }

    pub async fn send(&self, request: DaemonRequest) -> Result<DaemonResponse> {
        self.send_with_timeout(request, RESPONSE_TIMEOUT).await
    }

    /// Send a request and await the response, failing if the whole exchange
    /// (connecting, the capability handshake, writing the request and reading
    /// the reply) does not finish within `timeout`, so a hung daemon can't
    /// hang the caller forever. A daemon that stops reading can block a write
    /// as surely as a read: a Unix socket buffers only a few kilobytes.
    ///
    /// When the request needs operator class and a capability is reachable, it
    /// is presented first on the same connection: the daemon's classification
    /// is per connection, and this client opens one connection per request.
    async fn send_with_timeout(
        &self,
        request: DaemonRequest,
        timeout: Duration,
    ) -> Result<DaemonResponse> {
        match tokio::time::timeout(timeout, self.send_on_new_connection(request)).await {
            Ok(result) => result,
            Err(_) => Err(anyhow::Error::new(DaemonTimedOut { timeout })),
        }
    }

    async fn send_on_new_connection(&self, request: DaemonRequest) -> Result<DaemonResponse> {
        let mut stream = self.connect().await?;
        let (reader, mut writer) = stream.split();
        let mut reader = BufReader::new(reader);

        if Self::requires_operator_class(&request) {
            if let Some(capability) = self.operator_capability() {
                let presentation = exchange_line(
                    &mut writer,
                    &mut reader,
                    &DaemonRequest::PresentOperatorCapability(
                        impulse_ops::operator_capability::OperatorCapabilityPresentation {
                            token: capability.expose().to_string(),
                        },
                    ),
                    MAX_RESPONSE_SIZE,
                )
                .await?;
                if let DaemonResponse::Error { message, .. } = &presentation {
                    // Not fatal — the request below still goes out and fails
                    // with the daemon's own typed authorization error — but it
                    // must not be silent. A capability that exists and is
                    // refused means this connection is about to act as a
                    // non-operator, and an approval recorded that way is
                    // stamped `declared`, not `capability_authenticated`.
                    let warning = capability_refusal_warning(message);
                    tracing::warn!("{warning}");
                    eprintln!("{warning}");
                }
            }
        }

        let response = exchange_line(&mut writer, &mut reader, &request, MAX_RESPONSE_SIZE).await?;
        let DaemonResponse::Error { message, .. } = &response else {
            return Ok(response);
        };
        let request_type = crate::daemon::protocol::request_type_name(&request);
        if !is_unknown_request(message, request_type) {
            return Ok(response);
        }
        // An older daemon answers a request it has no variant for with a raw
        // parse error that lists every request it does know. Ask it for its
        // version on the same connection (it keeps reading after a parse
        // error) so the caller learns what to do instead.
        let ping = exchange_line(
            &mut writer,
            &mut reader,
            &DaemonRequest::Ping,
            MAX_RESPONSE_SIZE,
        );
        // Bounded on its own: if the version never comes, the parse error is
        // still the best diagnosis and must not be lost to the overall timeout.
        let daemon_version = match tokio::time::timeout(VERSION_PROBE_TIMEOUT, ping).await {
            Ok(Ok(DaemonResponse::Ok { result })) => {
                result.get("protocol_version").and_then(|v| v.as_u64())
            }
            _ => return Ok(response),
        };
        Ok(
            match version_mismatch_message(request_type, daemon_version) {
                // The daemon's own refusal (an invalid request) still holds.
                Some(message) => match response {
                    DaemonResponse::Error { refusal, .. } => {
                        DaemonResponse::Error { message, refusal }
                    }
                    other => other,
                },
                None => response,
            },
        )
    }

    pub async fn ping(&self) -> Result<bool> {
        let response = self.send(DaemonRequest::Ping).await?;

        match response {
            DaemonResponse::Ok { result } => Ok(result
                .get("pong")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)),
            DaemonResponse::Error { message, .. } => {
                anyhow::bail!("Ping failed: {}", message)
            }
            _ => anyhow::bail!("Ping: unexpected response type"),
        }
    }

    pub async fn status(&self) -> Result<serde_json::Value> {
        let response = self.send(DaemonRequest::Status).await?;

        match response {
            DaemonResponse::Ok { result } => Ok(result),
            DaemonResponse::Error { message, .. } => anyhow::bail!("Status failed: {}", message),
            _ => anyhow::bail!("Status: unexpected response type"),
        }
    }

    pub async fn create_session(
        &self,
        name: String,
        platform: Option<String>,
    ) -> Result<(String, String)> {
        let response = self
            .send(DaemonRequest::CreateSession { name, platform })
            .await?;

        match response {
            DaemonResponse::Ok { result } => {
                let session_id = result["session_id"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("Missing 'session_id' in response"))?
                    .to_string();
                let session_name = result["name"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("Missing 'name' in response"))?
                    .to_string();
                Ok((session_id, session_name))
            }
            DaemonResponse::Error { message, .. } => {
                anyhow::bail!("Create session failed: {}", message)
            }
            _ => anyhow::bail!("Create session: unexpected response type"),
        }
    }

    pub async fn end_session(&self, session_id: String, summary: String) -> Result<String> {
        let response = self
            .send(DaemonRequest::EndSession {
                session_id,
                summary,
            })
            .await?;

        match response {
            DaemonResponse::Ok { result } => Ok(result["session_id"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("Missing 'session_id' in response"))?
                .to_string()),
            DaemonResponse::Error { message, .. } => {
                anyhow::bail!("End session failed: {}", message)
            }
            _ => anyhow::bail!("End session: unexpected response type"),
        }
    }

    pub async fn track_file(&self, session_id: String, file_path: String) -> Result<()> {
        let response = self
            .send(DaemonRequest::TrackFile {
                session_id,
                file_path,
            })
            .await?;

        match response {
            DaemonResponse::Ok { .. } => Ok(()),
            DaemonResponse::Error { message, .. } => {
                anyhow::bail!("Track file failed: {}", message)
            }
            _ => anyhow::bail!("Track file: unexpected response type"),
        }
    }

    pub async fn check_conflict(
        &self,
        session_id: String,
        file_path: String,
    ) -> Result<(bool, Vec<String>)> {
        let response = self
            .send(DaemonRequest::CheckConflict {
                session_id,
                file_path,
            })
            .await?;

        match response {
            DaemonResponse::ConflictCheck {
                has_conflict,
                conflicting_sessions,
            } => Ok((has_conflict, conflicting_sessions)),
            DaemonResponse::Error { message, .. } => {
                anyhow::bail!("Check conflict failed: {}", message)
            }
            _ => anyhow::bail!("Check conflict: unexpected response type"),
        }
    }

    pub async fn track_tool(&self, session_id: String, tool_name: String) -> Result<()> {
        let response = self
            .send(DaemonRequest::TrackTool {
                session_id,
                tool_name,
            })
            .await?;

        match response {
            DaemonResponse::Ok { .. } => Ok(()),
            DaemonResponse::Error { message, .. } => {
                anyhow::bail!("Track tool failed: {}", message)
            }
            _ => anyhow::bail!("Track tool: unexpected response type"),
        }
    }

    pub async fn list_sessions(&self) -> Result<Vec<serde_json::Value>> {
        let response = self.send(DaemonRequest::ListSessions).await?;

        match response {
            DaemonResponse::Ok { result } => {
                let sessions = result.as_array().cloned().unwrap_or_default();
                Ok(sessions)
            }
            DaemonResponse::Error { message, .. } => {
                anyhow::bail!("List sessions failed: {}", message)
            }
            _ => anyhow::bail!("List sessions: unexpected response type"),
        }
    }

    pub async fn get_session(&self, session_id: String) -> Result<serde_json::Value> {
        let response = self.send(DaemonRequest::GetSession { session_id }).await?;

        match response {
            DaemonResponse::Ok { result } => Ok(result),
            DaemonResponse::Error { message, .. } => {
                anyhow::bail!("Get session failed: {}", message)
            }
            _ => anyhow::bail!("Get session: unexpected response type"),
        }
    }

    /// Send an acknowledged governed request and decode its typed response.
    ///
    /// Every producer acknowledgement flattens the governed task into the
    /// response object, so `T` may be the bare `GovernedTaskRun` or one of the
    /// richer v9 acknowledgement envelopes.
    async fn governed_response<T: serde::de::DeserializeOwned>(
        &self,
        request: DaemonRequest,
        operation: &str,
        timeout: Duration,
    ) -> Result<T> {
        let mut last_error = None;
        let mut response = None;
        for _ in 0..ACKNOWLEDGED_REQUEST_ATTEMPTS {
            match self.send_with_timeout(request.clone(), timeout).await {
                Ok(value) => {
                    response = Some(value);
                    break;
                }
                Err(error) => {
                    // A request that timed out may still be running in the
                    // daemon. Sending it again would race that attempt (a
                    // registration materializing a staged worktree would then
                    // fail on the first attempt's own checkout), so a timeout
                    // ends here. Other failures, such as a refused connection
                    // or a connection closed without a reply, are retried as
                    // before.
                    let timed_out = error.downcast_ref::<DaemonTimedOut>().is_some();
                    last_error = Some(error);
                    if timed_out {
                        break;
                    }
                }
            }
        }
        let response = response.ok_or_else(|| {
            last_error.unwrap_or_else(|| anyhow!("{operation}: daemon request failed"))
        })?;
        match response {
            DaemonResponse::Ok { result } => serde_json::from_value(result)
                .with_context(|| format!("{operation}: invalid governed task response")),
            DaemonResponse::Error { message, refusal } => Err(daemon_error(
                format!("{operation} failed: {message}"),
                refusal,
            )),
            DaemonResponse::Busy {
                resource,
                retry_after_ms,
            } => Err(daemon_busy_error(resource, retry_after_ms)),
            _ => anyhow::bail!("{operation}: unexpected response type"),
        }
    }

    /// Decode a producer response that may be a typed staged-configuration
    /// refusal instead of a record.
    ///
    /// Both shapes are `Ok` on the wire — a refusal is not a failure — so the
    /// discrimination happens here, on the `refused` flag, rather than leaving
    /// every caller to guess from the shape.
    async fn governed_producer_outcome<T: serde::de::DeserializeOwned>(
        &self,
        request: DaemonRequest,
        operation: &str,
        timeout: Duration,
    ) -> Result<GovernedProducerOutcome<T>> {
        let value: serde_json::Value = self.governed_response(request, operation, timeout).await?;
        if value
            .get("refused")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            let refusal = serde_json::from_value(value)
                .with_context(|| format!("{operation}: invalid staged-config refusal response"))?;
            return Ok(GovernedProducerOutcome::StagedConfigRefused(Box::new(
                refusal,
            )));
        }
        serde_json::from_value(value)
            .map(GovernedProducerOutcome::Recorded)
            .with_context(|| format!("{operation}: invalid governed producer response"))
    }

    pub async fn get_governed_task(
        &self,
        project_id: String,
        task_id: impulse_ops::governed_task::GovernedTaskId,
    ) -> Result<Option<impulse_ops::governed_task::GovernedTaskRun>> {
        match self
            .send(DaemonRequest::GetGovernedTask {
                project_id,
                task_id,
            })
            .await?
        {
            DaemonResponse::Ok { result } => {
                serde_json::from_value(result).context("get governed task: invalid daemon response")
            }
            DaemonResponse::Error { message, refusal } => Err(daemon_error(
                format!("get governed task failed: {message}"),
                refusal,
            )),
            DaemonResponse::Busy {
                resource,
                retry_after_ms,
            } => Err(daemon_busy_error(resource, retry_after_ms)),
            _ => anyhow::bail!("get governed task: unexpected response type"),
        }
    }

    pub async fn submit_governed_claim(
        &self,
        request: impulse_ops::governed_task::GovernedClaimRequest,
    ) -> Result<GovernedProducerOutcome<impulse_ops::governed_task::GovernedTaskRun>> {
        self.governed_producer_outcome(
            DaemonRequest::SubmitGovernedClaim { request },
            "submit governed claim",
            RESPONSE_TIMEOUT,
        )
        .await
    }

    pub async fn run_governed_verification(
        &self,
        request: impulse_ops::governed_task::GovernedVerificationRequest,
    ) -> Result<GovernedProducerOutcome<impulse_ops::governed_wiring::GovernedProducerAck>> {
        self.governed_producer_outcome(
            DaemonRequest::RunGovernedVerification { request },
            "run governed verification",
            GOVERNED_VERIFICATION_RESPONSE_TIMEOUT,
        )
        .await
    }

    pub async fn run_governed_supervisor_review(
        &self,
        request: impulse_ops::governed_task::GovernedSupervisorReviewRequest,
    ) -> Result<impulse_ops::governed_wiring::GovernedProducerAck> {
        self.governed_response(
            DaemonRequest::RunGovernedSupervisorReview { request },
            "run governed Supervisor review",
            RESPONSE_TIMEOUT,
        )
        .await
    }

    /// Fast-forward the canonical branch onto an accepted staged outcome
    /// (ADR-0019).
    ///
    /// A *blocked* promotion is a recorded acknowledgement: the outcome is on
    /// the task, and the run stays accepted. A staged-configuration refusal —
    /// submodule configuration the Builder introduced mid-run (ADR-0019 rule
    /// 13) — is the typed `StagedConfigRefused` outcome, exactly as for the
    /// claim and verification producers; nothing ran and nothing was recorded.
    /// Only a genuine failure — a non-operator connection, a task that is not
    /// staged or not accepted, a Git error — comes back as `Err`.
    pub async fn promote_governed_outcome(
        &self,
        request: impulse_ops::governed_wiring::GovernedPromotionRequest,
    ) -> Result<GovernedProducerOutcome<impulse_ops::governed_wiring::GovernedProducerAck>> {
        self.governed_producer_outcome(
            DaemonRequest::PromoteGovernedOutcome { request },
            "promote governed outcome",
            RESPONSE_TIMEOUT,
        )
        .await
    }

    /// Reclaim a finished staged worktree (ADR-0019).
    pub async fn discard_governed_staged_worktree(
        &self,
        request: impulse_ops::governed_wiring::GovernedStagedWorktreeDiscardRequest,
    ) -> Result<impulse_ops::governed_wiring::GovernedStagedWorktreeDiscardAck> {
        self.governed_response(
            DaemonRequest::DiscardGovernedStagedWorktree { request },
            "discard governed staged worktree",
            RESPONSE_TIMEOUT,
        )
        .await
    }

    /// One cursor-paged slice of the project's governed tasks, newest first
    /// (ADR-0025 rule 17, protocol v12).
    pub async fn list_governed_tasks_page(
        &self,
        request: impulse_ops::task_listing::ListGovernedTasksPageRequest,
    ) -> Result<impulse_ops::task_listing::GovernedTaskPage> {
        self.governed_response(
            DaemonRequest::ListGovernedTasksPage { request },
            "list governed task page",
            RESPONSE_TIMEOUT,
        )
        .await
    }

    /// Read the accepted-run memory review queue and the ledger revision a
    /// decision must name (ADR-0020).
    pub async fn list_memory_candidates(
        &self,
        project_id: String,
    ) -> Result<impulse_ops::memory_wiring::MemoryCandidateReviewSnapshot> {
        self.governed_response(
            DaemonRequest::ListMemoryCandidates {
                request: impulse_ops::memory_wiring::ListMemoryCandidatesRequest { project_id },
            },
            "list memory candidates",
            RESPONSE_TIMEOUT,
        )
        .await
    }

    /// Promote or dismiss one pending memory candidate (ADR-0020). Safe to
    /// retry: the daemon replays a request id it has already decided.
    pub async fn decide_memory_candidate(
        &self,
        decision: impulse_ops::memory_wiring::MemoryCandidateDecisionInput,
    ) -> Result<impulse_ops::memory_wiring::DecideMemoryCandidateAck> {
        self.governed_response(
            DaemonRequest::DecideMemoryCandidate {
                request: impulse_ops::memory_wiring::DecideMemoryCandidateRequest { decision },
            },
            "decide memory candidate",
            RESPONSE_TIMEOUT,
        )
        .await
    }

    /// Page the project's blackboard entries in key order (ADR-0023, protocol
    /// v11). Metadata only; `read_blackboard_entry` fetches content.
    pub async fn list_blackboard_entries(
        &self,
        request: impulse_ops::blackboard_wiring::ListBlackboardEntriesRequest,
    ) -> Result<impulse_ops::blackboard_wiring::BlackboardEntryPage> {
        self.governed_response(
            DaemonRequest::ListBlackboardEntries { request },
            "list blackboard entries",
            RESPONSE_TIMEOUT,
        )
        .await
    }

    /// Read one window of one live blackboard entry (ADR-0023, protocol v11).
    pub async fn read_blackboard_entry(
        &self,
        request: impulse_ops::blackboard_wiring::ReadBlackboardEntryRequest,
    ) -> Result<impulse_ops::blackboard_wiring::BlackboardReadResponse> {
        self.governed_response(
            DaemonRequest::ReadBlackboardEntry { request },
            "read blackboard entry",
            RESPONSE_TIMEOUT,
        )
        .await
    }

    pub async fn chat(
        &self,
        session_id: String,
        message: String,
        inject_mode: Option<String>,
        inject_explain: bool,
    ) -> Result<serde_json::Value> {
        let response = self
            .send(DaemonRequest::Chat {
                session_id,
                message,
                inject_mode,
                inject_explain,
            })
            .await?;

        match response {
            DaemonResponse::Ok { result } => Ok(result),
            DaemonResponse::Error { message, .. } => anyhow::bail!("Chat failed: {}", message),
            _ => anyhow::bail!("Chat: unexpected response type"),
        }
    }

    pub async fn agent_assist(&self, prompt: &str, context: Option<&str>) -> Result<String> {
        self.agent_assist_with_insights(prompt, context, Vec::new())
            .await
    }

    /// Agent assist with extracted insights for cross-pane context enrichment.
    pub async fn agent_assist_with_insights(
        &self,
        prompt: &str,
        context: Option<&str>,
        insights: Vec<crate::context_lifecycle::types::ExtractedInsight>,
    ) -> Result<String> {
        let response = self
            .send(DaemonRequest::AgentAssist {
                prompt: prompt.to_string(),
                context: context.map(|c| c.to_string()),
                insights,
            })
            .await?;

        match response {
            DaemonResponse::AgentAssistResult {
                success, response, ..
            } => {
                if success {
                    Ok(response)
                } else {
                    anyhow::bail!("Agent assist failed: {}", response)
                }
            }
            DaemonResponse::Error { message, .. } => {
                anyhow::bail!("Agent assist failed: {}", message)
            }
            DaemonResponse::Busy {
                resource,
                retry_after_ms,
            } => Err(daemon_busy_error(resource, retry_after_ms)),
            _ => anyhow::bail!("Agent assist: unexpected response type"),
        }
    }

    /// Get the conflict resolution history from the daemon's ConflictResolver.
    pub async fn get_conflict_history(
        &self,
    ) -> Result<Vec<crate::agent::coordinator::ConflictRecord>> {
        let response = self.send(DaemonRequest::GetConflictHistory).await?;

        match response {
            DaemonResponse::Ok { result } => {
                let history: Vec<crate::agent::coordinator::ConflictRecord> =
                    serde_json::from_value(result)
                        .context("Failed to parse conflict history response")?;
                Ok(history)
            }
            DaemonResponse::Error { message, .. } => {
                anyhow::bail!("Get conflict history failed: {}", message)
            }
            _ => anyhow::bail!("Get conflict history: unexpected response type"),
        }
    }

    /// Request a code review via the Impulse Agent (specialized endpoint).
    pub async fn agent_review_code(
        &self,
        file_path: &str,
        diff: &str,
        insights: Vec<crate::context_lifecycle::types::ExtractedInsight>,
    ) -> Result<String> {
        let response = self
            .send(DaemonRequest::AgentReviewCode {
                file_path: file_path.to_string(),
                diff: diff.to_string(),
                insights,
            })
            .await?;

        match response {
            DaemonResponse::AgentSpecializedResult {
                success, response, ..
            } => {
                if success {
                    Ok(response)
                } else {
                    anyhow::bail!("Agent review_code failed: {}", response)
                }
            }
            DaemonResponse::Error { message, .. } => {
                anyhow::bail!("Agent review_code failed: {}", message)
            }
            DaemonResponse::Busy {
                resource,
                retry_after_ms,
            } => Err(daemon_busy_error(resource, retry_after_ms)),
            _ => anyhow::bail!("Agent review_code: unexpected response type"),
        }
    }

    /// Request error analysis via the Impulse Agent (specialized endpoint).
    pub async fn agent_analyze_error(
        &self,
        error_text: &str,
        context: &str,
        insights: Vec<crate::context_lifecycle::types::ExtractedInsight>,
    ) -> Result<String> {
        let response = self
            .send(DaemonRequest::AgentAnalyzeError {
                error_text: error_text.to_string(),
                context: context.to_string(),
                insights,
            })
            .await?;

        match response {
            DaemonResponse::AgentSpecializedResult {
                success, response, ..
            } => {
                if success {
                    Ok(response)
                } else {
                    anyhow::bail!("Agent analyze_error failed: {}", response)
                }
            }
            DaemonResponse::Error { message, .. } => {
                anyhow::bail!("Agent analyze_error failed: {}", message)
            }
            DaemonResponse::Busy {
                resource,
                retry_after_ms,
            } => Err(daemon_busy_error(resource, retry_after_ms)),
            _ => anyhow::bail!("Agent analyze_error: unexpected response type"),
        }
    }

    /// Request a pane summary via the Impulse Agent (specialized endpoint).
    pub async fn agent_summarize_pane(
        &self,
        pane_id: usize,
        raw_output: &str,
        insights: Vec<crate::context_lifecycle::types::ExtractedInsight>,
    ) -> Result<String> {
        let response = self
            .send(DaemonRequest::AgentSummarizePane {
                pane_id,
                raw_output: raw_output.to_string(),
                insights,
            })
            .await?;

        match response {
            DaemonResponse::AgentSpecializedResult {
                success, response, ..
            } => {
                if success {
                    Ok(response)
                } else {
                    anyhow::bail!("Agent summarize_pane failed: {}", response)
                }
            }
            DaemonResponse::Error { message, .. } => {
                anyhow::bail!("Agent summarize_pane failed: {}", message)
            }
            DaemonResponse::Busy {
                resource,
                retry_after_ms,
            } => Err(daemon_busy_error(resource, retry_after_ms)),
            _ => anyhow::bail!("Agent summarize_pane: unexpected response type"),
        }
    }

    /// Clear resolved conflicts from the daemon's ConflictResolver.
    pub async fn clear_resolved_conflicts(&self) -> Result<bool> {
        let response = self.send(DaemonRequest::ClearResolvedConflicts).await?;

        match response {
            DaemonResponse::Ok { result } => Ok(result
                .get("cleared")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)),
            DaemonResponse::Error { message, .. } => {
                anyhow::bail!("Clear resolved conflicts failed: {}", message)
            }
            _ => anyhow::bail!("Clear resolved conflicts: unexpected response type"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncBufReadExt;

    /// Answer every connection's one request with `response`, for `connections`
    /// connections.
    async fn answer_with(
        listener: tokio::net::UnixListener,
        response: serde_json::Value,
        connections: usize,
    ) {
        for _ in 0..connections {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = tokio::io::split(stream);
            let mut reader = BufReader::new(reader);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            writer
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
            writer.flush().await.unwrap();
        }
    }

    fn page_request() -> impulse_ops::task_listing::ListGovernedTasksPageRequest {
        impulse_ops::task_listing::ListGovernedTasksPageRequest {
            project_id: "impulse-test".to_string(),
            cursor: None,
            limit: Some(0),
        }
    }

    #[tokio::test]
    async fn test_a_typed_refusal_reaches_the_caller_with_its_message_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("impulse.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(answer_with(
            listener,
            serde_json::json!({"type": "Error", "data": {
                "message": "governed task revision conflict: expected 1, current 4",
                "refusal": {"code": "RevisionConflict", "current_revision": 4}
            }}),
            1,
        ));

        let error = DaemonClient::new(socket)
            .list_governed_tasks_page(page_request())
            .await
            .expect_err("a refusal is an error");
        server.await.unwrap();
        assert_eq!(
            error.to_string(),
            "list governed task page failed: governed task revision conflict: expected 1, current 4"
        );
        let refusal = error
            .downcast_ref::<impulse_ops::refusal::RefusalError>()
            .expect("the refusal is typed");
        assert_eq!(
            refusal.code(),
            impulse_ops::refusal::RefusalCode::RevisionConflict
        );
        assert_eq!(refusal.current_revision(), Some(4));
    }

    #[tokio::test]
    async fn test_an_error_without_a_refusal_is_the_plain_error_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("impulse.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(answer_with(
            listener,
            serde_json::json!({"type": "Error", "data": {"message": "disk full"}}),
            1,
        ));

        let error = DaemonClient::new(socket)
            .list_governed_tasks_page(page_request())
            .await
            .expect_err("an error response is an error");
        server.await.unwrap();
        assert_eq!(
            error.to_string(),
            "list governed task page failed: disk full"
        );
        assert!(error
            .downcast_ref::<impulse_ops::refusal::RefusalError>()
            .is_none());
    }

    #[test]
    fn test_daemon_client_new_stores_path() {
        let client = DaemonClient::new(PathBuf::from("/tmp/test.sock"));
        assert_eq!(client.socket_path, PathBuf::from("/tmp/test.sock"));
    }

    fn approval_request() -> DaemonRequest {
        use impulse_ops::governed_task::{
            GovernedActor, GovernedActorKind, GovernedRecordId, GovernedRequestId, GovernedTaskId,
            GovernedTaskMutation, GovernedTaskMutationRequest, OperatorDecisionInput,
            OperatorDecisionKind,
        };
        DaemonRequest::MutateGovernedTask {
            request: GovernedTaskMutationRequest {
                request_id: GovernedRequestId::try_new("approve-1").unwrap(),
                project_id: "project-a".to_string(),
                task_id: GovernedTaskId::try_new("task-a").unwrap(),
                expected_revision: 4,
                mutation: GovernedTaskMutation::RecordOperatorDecision {
                    decision: OperatorDecisionInput {
                        actor: GovernedActor {
                            kind: GovernedActorKind::Operator,
                            id: "operator-a".to_string(),
                        },
                        supervisor_verdict_id: GovernedRecordId::try_new("verdict-a").unwrap(),
                        decision: OperatorDecisionKind::Approve,
                        rationale: "approved".to_string(),
                    },
                },
                fencing_generation: None,
            },
        }
    }

    #[test]
    fn test_capability_refusal_warning_names_the_downgrade_and_the_reason() {
        let warning = capability_refusal_warning("token does not match this daemon run");
        assert!(warning.starts_with("warning:"));
        assert!(warning.contains("token does not match this daemon run"));
        assert!(warning.contains("non-operator connection"));
        assert!(
            warning.contains("declared"),
            "the message must name the provenance downgrade, not just the refusal"
        );
    }

    #[test]
    fn test_an_unknown_request_is_recognized_from_the_daemons_real_parse_error() {
        let error = serde_json::from_str::<DaemonRequest>(r#"{"type":"Frobnicate","data":{}}"#)
            .unwrap_err();
        let message = format!("Failed to parse request: {error}");
        assert!(is_unknown_request(&message, "Frobnicate"), "{message}");
        assert!(!is_unknown_request(&message, "Ping"), "{message}");
        assert!(!is_unknown_request(
            "list failed: unknown variant `Frobnicate`",
            "Frobnicate"
        ));
    }

    #[test]
    fn test_version_mismatch_message_names_both_versions_and_the_fix() {
        let ours = crate::daemon::PROTOCOL_VERSION as u64;
        let older = version_mismatch_message("ReadBlackboardEntry", Some(ours - 1)).unwrap();
        assert!(
            older.contains(&format!("protocol v{}", ours - 1)),
            "{older}"
        );
        assert!(older.contains(&format!("protocol v{ours}")), "{older}");
        assert!(older.contains("`ReadBlackboardEntry`"), "{older}");
        assert!(older.contains("impulse-rs daemon --stop"), "{older}");

        let unversioned = version_mismatch_message("ReadBlackboardEntry", None).unwrap();
        assert!(
            unversioned.contains("does not report its version"),
            "{unversioned}"
        );

        let newer = version_mismatch_message("ReadBlackboardEntry", Some(ours + 1)).unwrap();
        assert!(newer.contains("Update this impulse-rs binary"), "{newer}");

        assert_eq!(
            version_mismatch_message("ReadBlackboardEntry", Some(ours)),
            None
        );
    }

    /// Serve one connection: answer the request with a real parse error for an
    /// unknown tag, then answer the follow-up with `ping_result`.
    async fn serve_an_older_daemon(
        listener: tokio::net::UnixListener,
        ping_result: serde_json::Value,
    ) -> Vec<serde_json::Value> {
        let (stream, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = tokio::io::split(stream);
        let mut reader = BufReader::new(reader);
        let mut received = Vec::new();
        for turn in 0..2 {
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap() == 0 {
                break;
            }
            let value: serde_json::Value = serde_json::from_str(&line).unwrap();
            let response = if turn == 0 {
                let tag = value["type"].as_str().unwrap().to_string();
                let unknown = format!(r#"{{"type":"{tag}X"}}"#);
                let error = serde_json::from_str::<DaemonRequest>(&unknown).unwrap_err();
                let message =
                    format!("Failed to parse request: {error}").replace(&format!("{tag}X"), &tag);
                serde_json::json!({"type": "Error", "data": {"message": message}})
            } else {
                serde_json::json!({"type": "Ok", "data": {"result": ping_result.clone()}})
            };
            received.push(value);
            writer
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
            writer.flush().await.unwrap();
        }
        received
    }

    fn blackboard_list_request() -> impulse_ops::blackboard_wiring::ListBlackboardEntriesRequest {
        impulse_ops::blackboard_wiring::ListBlackboardEntriesRequest {
            project_id: "demo".into(),
            prefix: None,
            after: None,
            limit: None,
        }
    }

    #[tokio::test]
    async fn test_an_older_daemon_reports_its_version_instead_of_a_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("impulse.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let older = crate::daemon::PROTOCOL_VERSION as u64 - 1;
        let server = tokio::spawn(serve_an_older_daemon(
            listener,
            serde_json::json!({"pong": true, "protocol_version": older}),
        ));

        let client = DaemonClient::new(socket);
        let error = client
            .list_blackboard_entries(blackboard_list_request())
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(&format!("protocol v{older}")), "{error}");
        assert!(error.contains("`ListBlackboardEntries`"), "{error}");
        assert!(error.contains("impulse-rs daemon --stop"), "{error}");
        assert!(!error.contains("expected one of"), "{error}");

        let received = server.await.unwrap();
        assert_eq!(received.len(), 2);
        assert_eq!(
            received[1]["type"], "Ping",
            "the version is asked on the same connection"
        );
    }

    #[tokio::test]
    async fn test_a_parse_error_from_a_same_version_daemon_is_shown_as_it_came() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("impulse.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(serve_an_older_daemon(
            listener,
            serde_json::json!({"pong": true, "protocol_version": crate::daemon::PROTOCOL_VERSION}),
        ));

        let client = DaemonClient::new(socket);
        let response = client
            .send(DaemonRequest::ListBlackboardEntries {
                request: blackboard_list_request(),
            })
            .await
            .unwrap();
        match response {
            DaemonResponse::Error { message, .. } => {
                assert!(message.starts_with("Failed to parse request:"), "{message}")
            }
            other => panic!("expected the daemon's own error, received {other:?}"),
        }
        let received = server.await.unwrap();
        assert_eq!(received.len(), 2);
        assert_eq!(received[1]["type"], "Ping", "the version was asked");
    }

    /// Answer one request with the daemon's real parse error for an unknown
    /// `ListBlackboardEntries`, and return the halves so the caller decides
    /// what happens next.
    async fn refuse_as_unknown(
        listener: tokio::net::UnixListener,
    ) -> (
        BufReader<tokio::io::ReadHalf<UnixStream>>,
        tokio::io::WriteHalf<UnixStream>,
    ) {
        let (stream, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = tokio::io::split(stream);
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let error = serde_json::from_str::<DaemonRequest>(r#"{"type":"ListBlackboardEntriesX"}"#)
            .unwrap_err();
        let message = format!("Failed to parse request: {error}")
            .replace("ListBlackboardEntriesX", "ListBlackboardEntries");
        let response = serde_json::json!({"type": "Error", "data": {"message": message}});
        writer
            .write_all(format!("{response}\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        (reader, writer)
    }

    fn assert_raw_parse_error(response: DaemonResponse) {
        match response {
            DaemonResponse::Error { message, .. } => {
                assert!(message.starts_with("Failed to parse request:"), "{message}")
            }
            other => panic!("expected the daemon's own error, received {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_a_daemon_that_closes_after_the_parse_error_keeps_its_error() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("impulse.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        // Dropping both halves closes the connection before any Ping is read.
        let server = tokio::spawn(async move { drop(refuse_as_unknown(listener).await) });

        let client = DaemonClient::new(socket);
        let response = client
            .send(DaemonRequest::ListBlackboardEntries {
                request: blackboard_list_request(),
            })
            .await
            .unwrap();
        server.await.unwrap();
        assert_raw_parse_error(response);
    }

    #[tokio::test]
    async fn test_a_silent_version_probe_keeps_the_parse_error() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("impulse.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut reader, writer) = refuse_as_unknown(listener).await;
            // Read the Ping and never answer it.
            let mut ping = String::new();
            reader.read_line(&mut ping).await.unwrap();
            let _ = done_rx.await;
            drop(writer);
            ping
        });

        let client = DaemonClient::new(socket);
        let started = std::time::Instant::now();
        let response = client
            .send(DaemonRequest::ListBlackboardEntries {
                request: blackboard_list_request(),
            })
            .await
            .unwrap();
        let waited = started.elapsed();
        assert!(waited >= VERSION_PROBE_TIMEOUT, "{waited:?}");
        assert!(waited < RESPONSE_TIMEOUT, "{waited:?}");
        assert_raw_parse_error(response);
        let _ = done_tx.send(());
        assert!(server.await.unwrap().contains("Ping"));
    }

    #[tokio::test]
    async fn test_a_refused_capability_still_sends_the_request_and_surfaces_the_daemon_error() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("impulse.sock");
        let capability = OperatorCapability::generate().unwrap();
        std::fs::write(
            OperatorCapability::path_for_socket(&socket),
            capability.expose(),
        )
        .unwrap();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = tokio::io::split(stream);
            let mut reader = BufReader::new(reader);
            let mut received = Vec::new();
            for response in [
                serde_json::json!({"type": "Error", "data": {"message": "operator capability rejected"}}),
                serde_json::json!({"type": "Error", "data": {"message": "requires an operator-class connection"}}),
            ] {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                received.push(serde_json::from_str::<DaemonRequest>(&line).unwrap());
                writer
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
                writer.flush().await.unwrap();
            }
            received
        });

        let client = DaemonClient::new(socket);
        let response = client.send(approval_request()).await.unwrap();
        match response {
            DaemonResponse::Error { message, .. } => {
                assert!(message.contains("operator-class"))
            }
            other => panic!("expected the daemon's typed refusal, received {other:?}"),
        }
        let received = server.await.unwrap();
        assert!(matches!(
            received[0],
            DaemonRequest::PresentOperatorCapability(_)
        ));
        assert!(
            matches!(received[1], DaemonRequest::MutateGovernedTask { .. }),
            "a refused presentation must not swallow the request"
        );
    }

    #[test]
    fn test_supervisor_permission_changes_present_the_operator_capability() {
        let change = DaemonRequest::RunSupervisorAction {
            action: impulse_ops::SupervisorAction::ResetBaselinePermissions { confirmed: true },
        };
        assert!(DaemonClient::requires_operator_class(&change));
        let focus = DaemonRequest::RunSupervisorAction {
            action: impulse_ops::SupervisorAction::FocusAgent {
                agent_id: "tab-1".to_string(),
                session_id: None,
            },
        };
        assert!(!DaemonClient::requires_operator_class(&focus));
    }

    #[test]
    fn test_only_governed_mutations_trigger_a_capability_handshake() {
        assert!(DaemonClient::requires_operator_class(&approval_request()));
        for request in [
            DaemonRequest::Ping,
            DaemonRequest::Status,
            DaemonRequest::ListGovernedTasks {
                project_id: "project-a".to_string(),
            },
            DaemonRequest::ListGovernedTasksPage {
                request: impulse_ops::task_listing::ListGovernedTasksPageRequest {
                    project_id: "project-a".to_string(),
                    cursor: None,
                    limit: None,
                },
            },
            DaemonRequest::ListMemoryCandidates {
                request: impulse_ops::memory_wiring::ListMemoryCandidatesRequest {
                    project_id: "project-a".to_string(),
                },
            },
            DaemonRequest::ListBlackboardEntries {
                request: impulse_ops::blackboard_wiring::ListBlackboardEntriesRequest {
                    project_id: "project-a".to_string(),
                    prefix: None,
                    after: None,
                    limit: None,
                },
            },
            DaemonRequest::ReadBlackboardEntry {
                request: impulse_ops::blackboard_wiring::ReadBlackboardEntryRequest {
                    project_id: "project-a".to_string(),
                    task_id: "spill:abc".to_string(),
                    json_pointer: None,
                    offset: 0,
                    limit: None,
                },
            },
        ] {
            assert!(
                !DaemonClient::requires_operator_class(&request),
                "reads must not pay for a handshake"
            );
        }
    }

    #[test]
    fn test_memory_decisions_present_the_operator_capability() {
        let decide = DaemonRequest::DecideMemoryCandidate {
            request: impulse_ops::memory_wiring::DecideMemoryCandidateRequest {
                decision: impulse_ops::memory_wiring::MemoryCandidateDecisionInput {
                    request_id: impulse_ops::governed_task::GovernedRequestId::try_new("decide-1")
                        .unwrap(),
                    project_id: "project-a".to_string(),
                    candidate_id: impulse_ops::memory_candidate::MemoryCandidateId::try_new(
                        format!("memory-candidate-{}", "a".repeat(64)),
                    )
                    .unwrap(),
                    decision: impulse_ops::memory_wiring::MemoryCandidateDecisionKind::Promote,
                    actor: impulse_ops::governed_task::GovernedActor {
                        kind: impulse_ops::governed_task::GovernedActorKind::Operator,
                        id: "operator".to_string(),
                    },
                    expected_ledger_revision: 0,
                },
            },
        };
        assert!(DaemonClient::requires_operator_class(&decide));
    }

    #[test]
    fn test_operator_capability_path_sits_beside_the_socket() {
        let client = DaemonClient::new(PathBuf::from("/tmp/sockets/impulse.sock"));
        assert_eq!(
            client.operator_capability_path(),
            PathBuf::from("/tmp/sockets/impulse.operator-cap")
        );
    }

    #[test]
    fn test_operator_capability_reads_the_published_file_and_rejects_junk() {
        let dir = tempfile::tempdir().unwrap();
        let client = DaemonClient::new(dir.path().join("impulse.sock"));
        assert!(
            client.operator_capability().is_none(),
            "an unpublished capability must resolve to None, not a panic"
        );

        let capability = OperatorCapability::generate().unwrap();
        std::fs::write(
            client.operator_capability_path(),
            format!("{}\n", capability.expose()),
        )
        .unwrap();
        assert_eq!(client.operator_capability().unwrap(), capability);

        std::fs::write(client.operator_capability_path(), "not-a-capability").unwrap();
        assert!(client.operator_capability().is_none());
    }

    #[tokio::test]
    async fn test_governed_mutation_presents_the_capability_before_the_request() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("impulse.sock");
        let capability = OperatorCapability::generate().unwrap();
        std::fs::write(
            OperatorCapability::path_for_socket(&socket),
            capability.expose(),
        )
        .unwrap();
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();

        let expected_token = capability.expose().to_string();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = tokio::io::split(stream);
            let mut reader = BufReader::new(reader);
            let mut received = Vec::new();
            for response in [
                serde_json::json!({"type": "Ok", "data": {"result": {"connection_class": "operator"}}}),
                serde_json::json!({"type": "Ok", "data": {"result": {"accepted": true}}}),
            ] {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                received.push(serde_json::from_str::<DaemonRequest>(&line).unwrap());
                writer
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
                writer.flush().await.unwrap();
            }
            received
        });

        let client = DaemonClient::new(socket);
        client.send(approval_request()).await.unwrap();
        let received = server.await.unwrap();

        assert!(
            matches!(
                &received[0],
                DaemonRequest::PresentOperatorCapability(presentation)
                    if presentation.token == expected_token
            ),
            "the capability must be presented first, on the same connection"
        );
        assert!(matches!(
            received[1],
            DaemonRequest::MutateGovernedTask { .. }
        ));
    }

    #[tokio::test]
    async fn test_governed_mutation_without_a_capability_sends_only_the_request() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("impulse.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = tokio::io::split(stream);
            let mut reader = BufReader::new(reader);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            writer
                .write_all(
                    b"{\"type\": \"Error\", \"data\": {\"message\": \"operator capability required\"}}\n",
                )
                .await
                .unwrap();
            writer.flush().await.unwrap();
            serde_json::from_str::<DaemonRequest>(&line).unwrap()
        });

        let client = DaemonClient::new(socket);
        let response = client.send(approval_request()).await.unwrap();
        assert!(matches!(response, DaemonResponse::Error { .. }));
        assert!(
            matches!(
                server.await.unwrap(),
                DaemonRequest::MutateGovernedTask { .. }
            ),
            "a scrubbed caller sends the request and surfaces the daemon's typed refusal"
        );
    }

    #[test]
    fn test_daemon_busy_error_preserves_resource_and_retry_hint() {
        let error = daemon_busy_error(impulse_ops::DaemonBusyResource::AgentTurn, 250);
        let message = error.to_string();
        assert!(message.contains("agent turn"));
        assert!(message.contains("250ms"));
    }

    /// Review finding: only the read was under the timeout. A daemon that
    /// stopped reading blocked the write of any request larger than the
    /// socket buffers (a few kilobytes on macOS) forever.
    #[tokio::test]
    async fn test_a_write_to_a_daemon_that_stops_reading_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("deaf.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let _hold = stream;
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });

        let client = DaemonClient::new(sock);
        let start = std::time::Instant::now();
        let result = client
            .send_with_timeout(
                DaemonRequest::TrackFile {
                    session_id: "s1".to_string(),
                    file_path: "x".repeat(2 * 1024 * 1024),
                },
                Duration::from_millis(200),
            )
            .await;
        let elapsed = start.elapsed();

        let err = result.expect_err("a daemon that never reads must not hang the client");
        assert!(err.to_string().contains("did not respond"), "{err}");
        assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
    }

    /// Review finding: the reply was read with no size limit.
    #[tokio::test]
    async fn test_a_reply_past_the_cap_is_refused() {
        let (mut writer, _sink) = tokio::io::duplex(1024);
        let reply = format!("{}\n", "x".repeat(1000));
        let mut reader = BufReader::new(reply.as_bytes());
        let err = exchange_line(&mut writer, &mut reader, &DaemonRequest::Ping, 100)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("longer than 100 bytes"), "{err}");

        let mut closed = BufReader::new(&b""[..]);
        let err = exchange_line(&mut writer, &mut closed, &DaemonRequest::Ping, 100)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("without a response"), "{err}");
    }

    /// Review finding: a request over the daemon's limit was written anyway;
    /// the daemon closed the connection mid-write, and the user saw only a
    /// broken pipe.
    #[tokio::test]
    async fn test_a_request_past_the_daemon_limit_is_refused_before_writing() {
        use tokio::io::AsyncReadExt;
        let (mut writer, mut sink) = tokio::io::duplex(64 * 1024);
        // Drained while the exchange runs, so a regression that writes the
        // request completes and fails the assertions instead of blocking on
        // a full pipe.
        let drained = tokio::spawn(async move {
            let mut written = Vec::new();
            let _ = sink.read_to_end(&mut written).await;
            written.len()
        });
        let mut reader = BufReader::new(&b"{}\n"[..]);
        let request = DaemonRequest::TrackFile {
            session_id: "s1".to_string(),
            file_path: "x".repeat(MAX_REQUEST_SIZE),
        };
        let result = exchange_line(&mut writer, &mut reader, &request, MAX_RESPONSE_SIZE).await;
        drop(writer);
        let written = drained.await.unwrap();

        let err = result.unwrap_err();
        assert!(err.to_string().contains("accepts at most"), "{err}");
        assert_eq!(written, 0, "{written} bytes were written");
    }

    /// Review finding: a governed request that timed out was sent again
    /// while the first attempt could still be running in the daemon, which
    /// for a staged registration then failed on the first attempt's own
    /// worktree.
    #[tokio::test]
    async fn test_a_timed_out_governed_request_is_not_sent_again() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("slow.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&connections);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let _hold = stream;
                    tokio::time::sleep(Duration::from_secs(30)).await;
                });
            }
        });

        let client = DaemonClient::new(sock);
        let result: Result<serde_json::Value> = client
            .governed_response(DaemonRequest::Ping, "probe", Duration::from_millis(200))
            .await;

        let err = result.expect_err("an unanswered request must fail");
        assert!(err.to_string().contains("did not respond"), "{err}");
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_send_times_out_when_daemon_never_responds() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("hang.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();

        // Accept the connection but never send a response.
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let _hold = stream;
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });

        let client = DaemonClient::new(sock);
        let start = std::time::Instant::now();
        let result = client
            .send_with_timeout(DaemonRequest::Ping, Duration::from_millis(200))
            .await;

        assert!(
            result.is_err(),
            "an unresponsive daemon must yield an error"
        );
        assert!(
            result.unwrap_err().to_string().contains("did not respond"),
            "error should explain the timeout"
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the call must fail promptly, not hang"
        );
    }

    #[test]
    fn test_daemon_client_default_path() {
        let client = DaemonClient::default_path();
        assert!(client
            .socket_path
            .to_str()
            .unwrap()
            .contains("impulse.sock"));
    }

    #[test]
    fn test_daemon_request_serialization() {
        let req = DaemonRequest::Ping;
        let json = serde_json::to_string(&req).unwrap();
        assert!(!json.is_empty());

        let req = DaemonRequest::CreateSession {
            name: "test".into(),
            platform: Some("claude".into()),
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("test"));
    }

    #[test]
    fn test_get_conflict_history_request_serialization() {
        let req = DaemonRequest::GetConflictHistory;
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("GetConflictHistory"));
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, DaemonRequest::GetConflictHistory));
    }

    #[test]
    fn test_clear_resolved_conflicts_request_serialization() {
        let req = DaemonRequest::ClearResolvedConflicts;
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("ClearResolvedConflicts"));
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, DaemonRequest::ClearResolvedConflicts));
    }

    #[test]
    fn test_agent_review_code_request_serialization() {
        let req = DaemonRequest::AgentReviewCode {
            file_path: "src/main.rs".to_string(),
            diff: "+ added line".to_string(),
            insights: Vec::new(),
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("AgentReviewCode"));
        assert!(json.contains("src/main.rs"));
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, DaemonRequest::AgentReviewCode { .. }));
    }

    #[test]
    fn test_agent_analyze_error_request_serialization() {
        let req = DaemonRequest::AgentAnalyzeError {
            error_text: "error[E0502]: cannot borrow".to_string(),
            context: "pane-1".to_string(),
            insights: Vec::new(),
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("AgentAnalyzeError"));
        assert!(json.contains("E0502"));
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, DaemonRequest::AgentAnalyzeError { .. }));
    }

    #[test]
    fn test_agent_summarize_pane_request_serialization() {
        let req = DaemonRequest::AgentSummarizePane {
            pane_id: 3,
            raw_output: "some terminal output".to_string(),
            insights: Vec::new(),
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("AgentSummarizePane"));
        assert!(json.contains("\"pane_id\":3"));
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, DaemonRequest::AgentSummarizePane { .. }));
    }

    #[test]
    fn test_agent_review_code_insights_default_empty() {
        // Ensure #[serde(default)] works — omit insights from JSON
        let json = r#"{"type":"AgentReviewCode","data":{"file_path":"test.rs","diff":""}}"#;
        let parsed: DaemonRequest = serde_json::from_str(json).unwrap();
        match parsed {
            DaemonRequest::AgentReviewCode { insights, .. } => {
                assert!(insights.is_empty(), "insights should default to empty vec");
            }
            _ => panic!("Expected AgentReviewCode"),
        }
    }

    #[test]
    fn test_agent_analyze_error_insights_default_empty() {
        let json = r#"{"type":"AgentAnalyzeError","data":{"error_text":"err","context":"ctx"}}"#;
        let parsed: DaemonRequest = serde_json::from_str(json).unwrap();
        match parsed {
            DaemonRequest::AgentAnalyzeError { insights, .. } => {
                assert!(insights.is_empty(), "insights should default to empty vec");
            }
            _ => panic!("Expected AgentAnalyzeError"),
        }
    }

    #[test]
    fn test_agent_summarize_pane_insights_default_empty() {
        let json = r#"{"type":"AgentSummarizePane","data":{"pane_id":1,"raw_output":"output"}}"#;
        let parsed: DaemonRequest = serde_json::from_str(json).unwrap();
        match parsed {
            DaemonRequest::AgentSummarizePane {
                insights, pane_id, ..
            } => {
                assert_eq!(pane_id, 1);
                assert!(insights.is_empty(), "insights should default to empty vec");
            }
            _ => panic!("Expected AgentSummarizePane"),
        }
    }

    #[test]
    fn test_agent_specialized_result_serialization() {
        let resp = DaemonResponse::AgentSpecializedResult {
            success: true,
            response: "review complete".to_string(),
        };
        let json = serde_json::to_string(&resp).unwrap();
        assert!(json.contains("AgentSpecializedResult"));
        assert!(json.contains("review complete"));
        let parsed: DaemonResponse = serde_json::from_str(&json).unwrap();
        match parsed {
            DaemonResponse::AgentSpecializedResult { success, response } => {
                assert!(success);
                assert_eq!(response, "review complete");
            }
            _ => panic!("Expected AgentSpecializedResult"),
        }
    }
}
