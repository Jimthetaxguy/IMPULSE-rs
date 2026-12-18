use std::sync::Arc;

use anyhow::Result;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::protocol::{self, Era, Incoming, RpcError, RpcRequest};
use crate::daemon::{read_bounded_line, BoundedLine, MAX_REQUEST_SIZE};
use crate::tooling::{Capability, ToolContext, ToolError, ToolRegistry};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpTransport {
    Stdio,
    Tcp(u16),
}

pub struct McpServer {
    registry: Arc<ToolRegistry>,
    ctx: ToolContext,
}

impl McpServer {
    pub fn new(registry: Arc<ToolRegistry>, ctx: ToolContext) -> Self {
        Self { registry, ctx }
    }

    pub async fn serve(&self, transport: McpTransport) -> Result<()> {
        match transport {
            McpTransport::Stdio => self.serve_stdio().await,
            McpTransport::Tcp(port) => self.serve_tcp(port).await,
        }
    }

    /// **Bounded reads (same-day fix; see `daemon::mod::read_bounded_line`'s
    /// doc for the full rationale):** this loop previously called
    /// `reader.read_line(&mut line)` with no size cap at all -- unlike
    /// `daemon::mod`'s connection loop, which at least had a (too-late)
    /// post-hoc check, this stdio path had no guard whatsoever. Any process
    /// piping stdin into this server could send unbounded non-newline bytes
    /// and OOM it. Reuses the daemon's `read_bounded_line`/`MAX_REQUEST_SIZE`
    /// so both JSON-line protocol readers in this codebase share one bound
    /// and one implementation.
    async fn serve_stdio(&self) -> Result<()> {
        let stdin = tokio::io::stdin();
        let stdout = tokio::io::stdout();
        let mut reader = BufReader::new(stdin);
        let mut writer = tokio::io::BufWriter::new(stdout);

        loop {
            let line = match read_bounded_line(&mut reader, MAX_REQUEST_SIZE).await? {
                BoundedLine::Eof => break,
                BoundedLine::TooLarge => {
                    let response = too_large_response();
                    writer
                        .write_all(serde_json::to_string(&response)?.as_bytes())
                        .await?;
                    writer.write_all(b"\n").await?;
                    writer.flush().await?;
                    // Same reasoning as `daemon::mod::handle_connection`: the
                    // remaining bytes of this oversized "line" are of
                    // unknown length, so there is no bounded way to
                    // resynchronize on the next `\n`. Close the stream.
                    break;
                }
                BoundedLine::Line(line) => line,
            };
            // A notification gets no reply, and nothing else may be written to
            // stdout: the MCP stdio transport reserves it for protocol messages.
            let Some(response) = self.handle_line(&line).await else {
                continue;
            };
            writer
                .write_all(serde_json::to_string(&response)?.as_bytes())
                .await?;
            writer.write_all(b"\n").await?;
            writer.flush().await?;
        }

        Ok(())
    }

    /// **Bounded reads (same-day fix):** `serve_tcp` binds to
    /// `127.0.0.1`, which is reachable by *any* local process on the
    /// machine, not just this daemon's own clients -- unlike stdio, this is
    /// a genuine local-multi-tenant attack surface. It had the same
    /// unbounded `read_line` with no size guard at all as `serve_stdio`;
    /// see [`Self::serve_stdio`]'s doc and `daemon::mod::read_bounded_line`
    /// for the full rationale. Reuses the same helper/constant.
    async fn serve_tcp(&self, port: u16) -> Result<()> {
        let addr = format!("127.0.0.1:{}", port);
        let listener = TcpListener::bind(&addr).await?;
        println!("MCP compatibility server listening on {}", addr);
        self.serve_listener(listener).await
    }

    /// Accept connections on a bound listener and serve each one.
    async fn serve_listener(&self, listener: TcpListener) -> Result<()> {
        loop {
            // A failed accept (EMFILE, a connection reset before accept)
            // used to end the server; it now waits briefly and goes on, as
            // the voice transports do.
            let socket = match listener.accept().await {
                Ok((socket, _)) => socket,
                Err(error) => {
                    tracing::warn!("MCP TCP accept failed: {error}");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
            };
            let registry = self.registry.clone();
            let ctx = self.ctx.clone();
            tokio::spawn(async move {
                let (reader, mut writer) = socket.into_split();
                let mut reader = BufReader::new(reader);
                let server = McpServer::new(registry, ctx);

                loop {
                    let line = match read_bounded_line(&mut reader, MAX_REQUEST_SIZE).await {
                        Ok(BoundedLine::Eof) => break,
                        Ok(BoundedLine::TooLarge) => {
                            let response = too_large_response();
                            let _ = writer
                                .write_all(
                                    serde_json::to_string(&response)
                                        .unwrap_or_default()
                                        .as_bytes(),
                                )
                                .await;
                            let _ = writer.write_all(b"\n").await;
                            break;
                        }
                        Ok(BoundedLine::Line(line)) => line,
                        Err(_) => break,
                    };

                    let Some(response) = server.handle_line(&line).await else {
                        continue;
                    };
                    if writer
                        .write_all(
                            serde_json::to_string(&response)
                                .unwrap_or_else(|_| {
                                    protocol::error_response(
                                        response.get("id").cloned().unwrap_or_default(),
                                        &RpcError::new(
                                            protocol::INTERNAL_ERROR,
                                            "failed to serialize response",
                                        ),
                                    )
                                    .to_string()
                                })
                                .as_bytes(),
                        )
                        .await
                        .is_err()
                    {
                        break;
                    }
                    if writer.write_all(b"\n").await.is_err() {
                        break;
                    }
                }
            });
        }
    }

    /// Answer one input line. `None` means the line was a JSON-RPC
    /// notification, which gets no reply.
    ///
    /// A line with `"jsonrpc": "2.0"` is served as MCP (see
    /// [`protocol`] for the two protocol eras). A line without it is the
    /// older Impulse JSON-line shape and is answered by
    /// [`Self::process_request`].
    pub async fn handle_line(&self, line: &str) -> Option<serde_json::Value> {
        match protocol::parse_line(line) {
            Incoming::Bare(request) => Some(self.process_bare(&request).await),
            Incoming::Notification => None,
            Incoming::Reject(response) => Some(response),
            Incoming::Request(request) => {
                let id = request.id.clone();
                Some(match self.dispatch(request).await {
                    Ok(result) => protocol::result_response(id, result),
                    Err(error) => protocol::error_response(id, &error),
                })
            }
        }
    }

    /// Answer one JSON-RPC request.
    async fn dispatch(&self, request: RpcRequest) -> Result<serde_json::Value, RpcError> {
        // `initialize` belongs to the handshake era, so its result is never
        // given 2026-07-28 fields, whatever metadata the request carried.
        let modern = matches!(request.era, Era::Modern(_)) && request.method != "initialize";
        let params = &request.params;
        let (result, cacheable) = match request.method.as_str() {
            "initialize" => (self.initialize(params), false),
            // `ping` was removed in 2026-07-28 but is part of every
            // handshake-era revision.
            "ping" if !modern => (serde_json::json!({}), false),
            "server/discover" => (self.discover(), true),
            "tools/list" => (self.mcp_tools(), true),
            "tools/call" => (self.mcp_call(params).await?, false),
            "resources/list" => (self.list_resources(), true),
            "resources/read" => {
                let uri = resource_uri(params)?;
                let result = self
                    .read_resource(uri)
                    .map_err(|error| error.into_rpc_error(uri))?;
                (result, true)
            }
            // No resource templates; answered so clients that list them on
            // seeing the resources capability don't log an error.
            "resources/templates/list" => (serde_json::json!({ "resourceTemplates": [] }), true),
            other => {
                return Err(RpcError::new(
                    protocol::METHOD_NOT_FOUND,
                    format!("Method not found: {other}"),
                ))
            }
        };
        Ok(if modern {
            protocol::decorate_modern(result, cacheable)
        } else {
            result
        })
    }

    fn capabilities(&self) -> serde_json::Value {
        serde_json::json!({ "tools": {}, "resources": {} })
    }

    /// The handshake-era `initialize` result. A modern-only client never
    /// sends `initialize`; a dual-era client that does gets legacy semantics.
    fn initialize(&self, params: &serde_json::Value) -> serde_json::Value {
        let requested = params.get("protocolVersion").and_then(|v| v.as_str());
        serde_json::json!({
            "protocolVersion": protocol::negotiate_legacy(requested),
            "capabilities": self.capabilities(),
            "serverInfo": protocol::server_info(),
        })
    }

    fn discover(&self) -> serde_json::Value {
        serde_json::json!({
            "supportedVersions": protocol::supported_versions(),
            "capabilities": self.capabilities(),
        })
    }

    /// `tools/list` in MCP's shape: `inputSchema`, with Impulse's own
    /// capability and source labels under `_meta`. The registry already
    /// returns tools sorted by name, which the 2026-07-28 revision asks for.
    fn mcp_tools(&self) -> serde_json::Value {
        let tools: Vec<_> = self
            .registry
            .schema_json()
            .into_iter()
            .map(|tool| {
                serde_json::json!({
                    "name": tool["name"],
                    "description": tool["description"],
                    "inputSchema": tool["input_schema"],
                    "_meta": {
                        "dev.impulse/capabilities": tool["capabilities"],
                        "dev.impulse/source": tool["source"],
                    },
                })
            })
            .collect();
        serde_json::json!({ "tools": tools })
    }

    /// `tools/call`. An unknown tool or malformed arguments are protocol
    /// errors; a tool that runs and fails is a result with `isError`, so the
    /// model sees why.
    async fn mcp_call(&self, params: &serde_json::Value) -> Result<serde_json::Value, RpcError> {
        let name = params
            .get("name")
            .and_then(|value| value.as_str())
            .ok_or_else(|| RpcError::invalid_params("tools/call needs a string name"))?;
        let arguments = match params.get("arguments") {
            None | Some(serde_json::Value::Null) => serde_json::json!({}),
            Some(arguments @ serde_json::Value::Object(_)) => arguments.clone(),
            Some(_) => return Err(RpcError::invalid_params("arguments must be an object")),
        };
        match self.registry.execute(name, arguments, &self.ctx).await {
            Ok(result) => Ok(mcp_tool_result(result.output)),
            Err(ToolError::NotFound(_)) => {
                Err(RpcError::invalid_params(format!("Unknown tool: {name}")))
            }
            Err(err) => Ok(serde_json::json!({
                "content": [{"type": "text", "text": format!("Error: {err}")}],
                "isError": true
            })),
        }
    }

    /// Answer a request in the older Impulse JSON-line shape.
    pub async fn process_request(&self, request_str: &str) -> serde_json::Value {
        match serde_json::from_str::<serde_json::Value>(request_str) {
            Ok(request) => self.process_bare(&request).await,
            Err(err) => serde_json::json!({
                "error": {"code": -32700, "message": format!("Parse error: {}", err)}
            }),
        }
    }

    async fn process_bare(&self, request: &serde_json::Value) -> serde_json::Value {
        let method = request
            .get("method")
            .and_then(|value| value.as_str())
            .unwrap_or("");

        match method {
            "tools/list" => {
                let tools: Vec<_> = self
                    .registry
                    .schema_json()
                    .into_iter()
                    .map(|tool| {
                        serde_json::json!({
                            "name": tool["name"],
                            "description": tool["description"],
                            "input_schema": tool["input_schema"],
                            "capabilities": tool["capabilities"],
                            "source": tool["source"],
                        })
                    })
                    .collect();
                serde_json::json!({ "tools": tools })
            }
            "tools/call" => {
                let params = request.get("params").unwrap_or(request);
                let name = params
                    .get("name")
                    .and_then(|value| value.as_str())
                    .unwrap_or("");
                let arguments = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}));

                match self.registry.execute(name, arguments, &self.ctx).await {
                    Ok(result) => render_tool_result(result.output),
                    Err(err) => serde_json::json!({
                        "content": [{"type": "text", "text": format!("Error: {}", err)}],
                        "isError": true
                    }),
                }
            }
            "resources/list" => self.list_resources(),
            "resources/read" => {
                let params = request.get("params").unwrap_or(request);
                let uri = params.get("uri").and_then(|v| v.as_str()).unwrap_or("");
                self.read_resource(uri).unwrap_or_else(|error| {
                    let (code, message) = error.into_bare_error(uri);
                    serde_json::json!({ "error": {"code": code, "message": message} })
                })
            }
            _ => serde_json::json!({
                "error": {"code": -32601, "message": "Method not found"}
            }),
        }
    }
}

impl McpServer {
    /// Whether this server's tool permissions let a client read `path`.
    ///
    /// Resources are files, so they follow the rule a file-reading tool
    /// follows under the same context: the `filesystem_read` capability and
    /// the configured read roots (`tool_execution.allowed_read_roots`).
    /// Before, `resources/list` and `resources/read` checked neither, so a
    /// client could read these files even where every file-reading tool was
    /// refused.
    /// The path to read for a resource file, when this server's file-read
    /// permissions allow it. The path is resolved once (symlinks and `..`)
    /// and that same path is both checked and read, so a symlink swapped in
    /// between the two can't redirect the read. `config.json` is checked
    /// against the roots only, because what is served from it is its
    /// shareable view, not the file.
    fn readable_resource_path(&self, path: &std::path::Path) -> Option<std::path::PathBuf> {
        if !self
            .ctx
            .allowed_capabilities
            .contains(&Capability::FileSystemRead)
        {
            return None;
        }
        let resolved = crate::tooling::secure_resolve(path);
        let allowed = if path.file_name() == Some(std::ffi::OsStr::new("config.json")) {
            self.ctx.is_path_in_roots(&resolved, false)
        } else {
            self.ctx.is_path_allowed(&resolved, false)
        };
        allowed.then_some(resolved)
    }

    /// List available Impulse resources for MCP clients.
    fn list_resources(&self) -> serde_json::Value {
        let base = &self.ctx.impulse_dir;
        let mut resources = Vec::new();

        // Core data files that Impulse manages.
        let resource_defs = [
            (
                "impulse://genome",
                "GENOME.md",
                "Permanent decisions and preferences",
                "text/markdown",
            ),
            (
                "impulse://history",
                "HISTORY.jsonl",
                "Append-only session log",
                "application/jsonl",
            ),
            (
                "impulse://live-state",
                "LIVE_STATE.json",
                "Active session state (ephemeral)",
                "application/json",
            ),
            (
                "impulse://config",
                "config.json",
                "Runtime configuration",
                "application/json",
            ),
        ];

        for (uri, filename, desc, mime) in &resource_defs {
            let path = base.join(filename);
            if path.exists() && self.readable_resource_path(&path).is_some() {
                resources.push(serde_json::json!({
                    "uri": uri,
                    "name": filename,
                    "description": desc,
                    "mimeType": mime,
                }));
            }
        }

        serde_json::json!({ "resources": resources })
    }

    /// Read an Impulse resource by URI.
    fn read_resource(&self, uri: &str) -> Result<serde_json::Value, ResourceError> {
        let base = &self.ctx.impulse_dir;

        let filename = match uri {
            "impulse://genome" => "GENOME.md",
            "impulse://history" => "HISTORY.jsonl",
            "impulse://live-state" => "LIVE_STATE.json",
            "impulse://config" => "config.json",
            _ => return Err(ResourceError::UnknownUri),
        };

        let Some(path) = self.readable_resource_path(&base.join(filename)) else {
            return Err(ResourceError::NotPermitted);
        };
        match std::fs::read_to_string(&path) {
            Ok(content) => {
                let content = if filename == "config.json" {
                    effective_config_text(&content).ok_or(ResourceError::InvalidConfig)?
                } else {
                    content
                };
                let (content, mime) = resource_body(filename, content);
                Ok(serde_json::json!({
                    "contents": [{
                        "uri": uri,
                        "mimeType": mime,
                        "text": content,
                    }]
                }))
            }
            Err(error) => Err(ResourceError::Unreadable { filename, error }),
        }
    }
}

/// Why a resource could not be read.
#[derive(Debug)]
enum ResourceError {
    /// The URI names no Impulse resource.
    UnknownUri,
    /// This server's permissions don't let a client read the resource.
    NotPermitted,
    /// `config.json` isn't valid configuration, so it is not served: only
    /// the fields `Config` writes to disk are, never the file as it stands.
    InvalidConfig,
    /// The resource's file could not be read.
    Unreadable {
        filename: &'static str,
        error: std::io::Error,
    },
}

impl ResourceError {
    /// The JSON-RPC error. A known resource whose file is absent is not
    /// listed by `resources/list` either, so to the client it does not
    /// exist, and MCP asks for -32602 then; other read failures are -32603.
    fn into_rpc_error(self, uri: &str) -> RpcError {
        let data = Some(serde_json::json!({ "uri": uri }));
        match self {
            Self::UnknownUri => RpcError {
                data,
                ..RpcError::invalid_params(format!("Unknown resource URI: {uri}"))
            },
            // Not listed either, so like a missing resource it is -32602; the
            // message says why, so an operator can tell it from a typo.
            Self::NotPermitted => RpcError {
                data,
                ..RpcError::invalid_params(not_permitted_message(uri))
            },
            Self::InvalidConfig => RpcError {
                data,
                ..RpcError::new(protocol::INTERNAL_ERROR, INVALID_CONFIG_MESSAGE)
            },
            Self::Unreadable { error, .. } if error.kind() == std::io::ErrorKind::NotFound => {
                RpcError {
                    data,
                    ..RpcError::invalid_params(format!("Resource not found: {uri}"))
                }
            }
            Self::Unreadable { filename, error } => RpcError::new(
                protocol::INTERNAL_ERROR,
                format!("Failed to read {filename}: {error}"),
            ),
        }
    }

    /// The code and message in the older Impulse shape, which is unchanged.
    fn into_bare_error(self, uri: &str) -> (i64, String) {
        match self {
            Self::UnknownUri => (
                protocol::INVALID_PARAMS,
                format!("Unknown resource URI: {uri}"),
            ),
            Self::NotPermitted => (protocol::INVALID_PARAMS, not_permitted_message(uri)),
            Self::InvalidConfig => (protocol::INTERNAL_ERROR, INVALID_CONFIG_MESSAGE.into()),
            Self::Unreadable { filename, error } => (
                protocol::INTERNAL_ERROR,
                format!("Failed to read {filename}: {error}"),
            ),
        }
    }
}

fn not_permitted_message(uri: &str) -> String {
    format!("Resource {uri} is outside this server's read permissions")
}

const INVALID_CONFIG_MESSAGE: &str =
    "config.json is not valid Impulse configuration, so it is not served";

/// `config.json` as [`crate::state::config_view::shareable_config`] shows it,
/// pretty-printed. `None` when the file isn't valid configuration.
fn effective_config_text(raw: &str) -> Option<String> {
    serde_json::to_string_pretty(&crate::state::config_view::shareable_config(raw)?).ok()
}

/// The text and MIME type a resource file is served as. `add-decision` and
/// `init` store GENOME.md as JSON, which was served labelled
/// `text/markdown`; it is served as the Markdown it renders to now. A
/// hand-written Markdown genome is served as it is, and JSON that isn't a
/// genome is labelled as JSON.
fn resource_body(filename: &str, content: String) -> (String, &'static str) {
    if filename.ends_with(".md") {
        if let Ok(genome) = serde_json::from_str::<crate::memory::Genome>(&content) {
            return (genome.to_markdown(), "text/markdown");
        }
        if serde_json::from_str::<serde_json::Value>(&content).is_ok() {
            return (content, "application/json");
        }
        return (content, "text/markdown");
    }
    let mime = if filename.ends_with(".jsonl") {
        "application/jsonl"
    } else {
        "application/json"
    };
    (content, mime)
}

fn too_large_response() -> serde_json::Value {
    protocol::error_response(
        serde_json::Value::Null,
        &RpcError::new(
            protocol::INVALID_REQUEST,
            format!("Request too large (max {} bytes)", MAX_REQUEST_SIZE),
        ),
    )
}

fn resource_uri(params: &serde_json::Value) -> Result<&str, RpcError> {
    params
        .get("uri")
        .and_then(|value| value.as_str())
        .ok_or_else(|| RpcError::invalid_params("resources/read needs a string uri"))
}

/// A tool's output as MCP content. MCP has no `json` content type, so
/// structured output is sent as JSON text, and also as `structuredContent`
/// when it is an object (the form every supported revision accepts).
fn mcp_tool_result(output: serde_json::Value) -> serde_json::Value {
    match output {
        serde_json::Value::String(text) => {
            serde_json::json!({ "content": [{"type": "text", "text": text}], "isError": false })
        }
        other => {
            let text = serde_json::to_string(&other).unwrap_or_default();
            let mut result = serde_json::json!({
                "content": [{"type": "text", "text": text}],
                "isError": false,
            });
            if other.is_object() {
                result["structuredContent"] = other;
            }
            result
        }
    }
}

fn render_tool_result(output: serde_json::Value) -> serde_json::Value {
    match output {
        serde_json::Value::String(text) => {
            serde_json::json!({ "content": [{"type": "text", "text": text}] })
        }
        other => serde_json::json!({ "content": [{"type": "json", "json": other}] }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tooling::{
        Capability, DynamicTool, ExecutionOrigin, ToolCategory, ToolContext, ToolDescriptor,
        ToolError, ToolRegistry, ToolResult,
    };
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct AdmissionProbe {
        id: &'static str,
        capability: Capability,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl DynamicTool for AdmissionProbe {
        fn id(&self) -> &str {
            self.id
        }

        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                id: self.id.into(),
                name: self.id.into(),
                description: "Admission test probe".into(),
                version: "1.0.0".into(),
                category: ToolCategory::Utility,
                params: Vec::new(),
            }
        }

        fn validate_params(
            &self,
            params: &serde_json::Value,
        ) -> std::result::Result<(), ToolError> {
            if params.is_object() {
                Ok(())
            } else {
                Err(ToolError::InvalidParams(
                    "arguments must be an object".into(),
                ))
            }
        }

        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &ToolContext,
        ) -> std::result::Result<ToolResult, ToolError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ToolResult::text("probe executed"))
        }

        fn required_capabilities(&self) -> Vec<Capability> {
            vec![self.capability]
        }
    }

    fn test_server() -> McpServer {
        McpServer::new(
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext {
                execution_origin: ExecutionOrigin::Test,
                ..ToolContext::with_all_capabilities()
            },
        )
    }

    async fn invoke_daemon_request(
        request: crate::daemon::protocol::DaemonRequest,
        registry: &ToolRegistry,
        tool_context: &ToolContext,
        state: &crate::state::SharedState,
    ) -> crate::daemon::protocol::DaemonResponse {
        use crate::daemon::actor_provenance::ConnectionClass;
        use crate::daemon::handlers::ProcessRequestContext;

        let wire = serde_json::to_vec(&request).unwrap();
        let request = serde_json::from_slice(&wire).unwrap();
        let terminal_telemetry = Arc::new(tokio::sync::RwLock::new(
            crate::ops_workbench::TerminalOpsTelemetryStore::default(),
        ));
        let supervisor_session_override = Arc::new(tokio::sync::RwLock::new(None));
        let conflict_resolver = Arc::new(tokio::sync::RwLock::new(
            crate::agent::coordinator::ConflictResolver::new(),
        ));
        let delegation_tracker = Arc::new(tokio::sync::RwLock::new(
            crate::delegation::DelegationTracker::new(),
        ));
        let cached_agent: Arc<tokio::sync::Mutex<Option<crate::agent::ImpulseAgent>>> =
            Arc::new(tokio::sync::Mutex::new(None));

        crate::daemon::handlers::process_request(
            request,
            ProcessRequestContext {
                state: state.clone(),
                registry,
                tool_context,
                terminal_telemetry: &terminal_telemetry,
                supervisor_session_override: &supervisor_session_override,
                conflict_resolver: &conflict_resolver,
                delegation_tracker: &delegation_tracker,
                cached_agent: &cached_agent,
                connection_class: ConnectionClass::NonOperator,
            },
        )
        .await
    }

    #[tokio::test]
    async fn test_mcp_request_parsing() {
        let response = test_server()
            .process_request(r#"{"method":"tools/list"}"#)
            .await;
        assert!(response["tools"].is_array());
        assert!(response["tools"][0]["source"].is_string());
    }

    #[tokio::test]
    async fn test_mcp_tools_list_does_not_advertise_document_extract() {
        // Stage 1b-B: document_extract was a stub whose default path always
        // errored ("Python extraction not yet wired") and is superseded by
        // document_read (xlsx/csv/docx/pdf/txt/md). It was deleted from
        // src/tooling/builtin, so MCP's tools/list -- which enumerates
        // whatever ToolRegistry has registered -- must no longer list it.
        let response = test_server()
            .process_request(r#"{"method":"tools/list"}"#)
            .await;
        let tools = response["tools"].as_array().expect("tools is an array");
        assert!(
            !tools.iter().any(|tool| tool["name"] == "document_extract"),
            "document_extract must not be advertised: {tools:?}"
        );
    }

    #[tokio::test]
    async fn test_mcp_tool_response() {
        let response = test_server()
            .process_request(
                r#"{"method":"tools/call","params":{"name":"system_info","arguments":{}}}"#,
            )
            .await;
        assert!(response["content"].is_array());
        assert_ne!(response["isError"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn test_mcp_and_daemon_tool_calls_share_deny_by_default_admission() {
        let read_calls = Arc::new(AtomicUsize::new(0));
        let write_calls = Arc::new(AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        registry
            .register(Box::new(AdmissionProbe {
                id: "read_probe",
                capability: Capability::FileSystemRead,
                calls: read_calls.clone(),
            }))
            .unwrap();
        registry
            .register(Box::new(AdmissionProbe {
                id: "write_probe",
                capability: Capability::FileSystemWrite,
                calls: write_calls.clone(),
            }))
            .unwrap();
        let registry = Arc::new(registry);
        let temp = tempfile::tempdir().unwrap();
        let state = Arc::new(crate::state::State::new(temp.path().to_path_buf()).unwrap());
        let config = crate::state::Config::default();
        let mcp_context = crate::handlers::build_remote_tool_context(
            temp.path(),
            &config,
            ExecutionOrigin::Mcp,
            None,
        );
        let daemon_context = crate::handlers::build_remote_tool_context(
            temp.path(),
            &config,
            ExecutionOrigin::Daemon,
            None,
        );
        assert_eq!(
            mcp_context.allowed_capabilities,
            daemon_context.allowed_capabilities
        );
        assert!(mcp_context.has_capability(Capability::FileSystemRead));
        assert!(!mcp_context.has_capability(Capability::FileSystemWrite));

        let mcp = McpServer::new(registry.clone(), mcp_context);
        let mcp_read = mcp
            .process_request(
                r#"{"method":"tools/call","params":{"name":"read_probe","arguments":{}}}"#,
            )
            .await;
        assert_ne!(mcp_read["isError"], serde_json::json!(true));
        assert_eq!(read_calls.load(Ordering::SeqCst), 1);

        let mcp_bad_args = mcp
            .process_request(
                r#"{"method":"tools/call","params":{"name":"read_probe","arguments":[]}}"#,
            )
            .await;
        assert_eq!(mcp_bad_args["isError"], serde_json::json!(true));
        assert!(mcp_bad_args["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Invalid parameters"));
        assert_eq!(read_calls.load(Ordering::SeqCst), 1);

        let mcp_denied = mcp
            .process_request(
                r#"{"method":"tools/call","params":{"name":"write_probe","arguments":{}}}"#,
            )
            .await;
        assert_eq!(mcp_denied["isError"], serde_json::json!(true));
        assert!(mcp_denied["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Missing required capability"));
        assert_eq!(write_calls.load(Ordering::SeqCst), 0);

        let daemon_denied = invoke_daemon_request(
            crate::daemon::protocol::DaemonRequest::InvokeTool {
                name: "write_probe".into(),
                params: serde_json::json!({}),
            },
            registry.as_ref(),
            &daemon_context,
            &state,
        )
        .await;
        match daemon_denied {
            crate::daemon::protocol::DaemonResponse::Error { message } => {
                assert!(message.contains("Missing required capability"), "{message}");
            }
            other => panic!("expected a denied tool error, got {other:?}"),
        }
        assert_eq!(write_calls.load(Ordering::SeqCst), 0);

        let daemon_bad_args = invoke_daemon_request(
            crate::daemon::protocol::DaemonRequest::InvokeTool {
                name: "read_probe".into(),
                params: serde_json::json!([]),
            },
            registry.as_ref(),
            &daemon_context,
            &state,
        )
        .await;
        match daemon_bad_args {
            crate::daemon::protocol::DaemonResponse::Error { message } => {
                assert!(message.contains("Invalid parameters"), "{message}");
            }
            other => panic!("expected malformed arguments to fail, got {other:?}"),
        }
        assert_eq!(read_calls.load(Ordering::SeqCst), 1);

        let daemon_read = invoke_daemon_request(
            crate::daemon::protocol::DaemonRequest::InvokeTool {
                name: "read_probe".into(),
                params: serde_json::json!({}),
            },
            registry.as_ref(),
            &daemon_context,
            &state,
        )
        .await;
        assert!(matches!(
            daemon_read,
            crate::daemon::protocol::DaemonResponse::Ok { .. }
        ));
        assert_eq!(read_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_mcp_resources_list() {
        let dir = tempfile::TempDir::new().unwrap();
        let impulse_dir = dir.path().to_path_buf();
        // Create a GENOME.md and config.json so they appear in listing.
        std::fs::write(impulse_dir.join("GENOME.md"), "# Test").unwrap();
        std::fs::write(impulse_dir.join("config.json"), "{}").unwrap();

        let server = McpServer::new(
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext {
                impulse_dir,
                execution_origin: ExecutionOrigin::Test,
                ..ToolContext::with_all_capabilities()
            },
        );
        let response = server
            .process_request(r#"{"method":"resources/list"}"#)
            .await;
        let resources = response["resources"].as_array().unwrap();
        assert!(resources.len() >= 2);

        let uris: Vec<&str> = resources.iter().filter_map(|r| r["uri"].as_str()).collect();
        assert!(uris.contains(&"impulse://genome"));
        assert!(uris.contains(&"impulse://config"));
    }

    #[tokio::test]
    async fn test_mcp_resources_read_genome() {
        let dir = tempfile::TempDir::new().unwrap();
        let impulse_dir = dir.path().to_path_buf();
        std::fs::write(
            impulse_dir.join("GENOME.md"),
            "# My Decisions\n\n- Use Rust",
        )
        .unwrap();

        let server = McpServer::new(
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext {
                impulse_dir,
                execution_origin: ExecutionOrigin::Test,
                ..ToolContext::with_all_capabilities()
            },
        );
        let response = server
            .process_request(r#"{"method":"resources/read","params":{"uri":"impulse://genome"}}"#)
            .await;
        let contents = response["contents"].as_array().unwrap();
        assert_eq!(contents.len(), 1);
        assert_eq!(contents[0]["uri"], "impulse://genome");
        assert_eq!(contents[0]["mimeType"], "text/markdown");
        assert!(contents[0]["text"]
            .as_str()
            .unwrap()
            .contains("My Decisions"));
    }

    /// Review finding: the genome resource served the stored JSON labelled
    /// `text/markdown`.
    #[tokio::test]
    async fn test_mcp_resources_read_a_json_genome_as_markdown() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut genome = crate::memory::Genome::new();
        genome.add_decision("Use Rust".into(), Some("speed".into()), Vec::new());
        std::fs::write(
            dir.path().join("GENOME.md"),
            serde_json::to_string_pretty(&genome).unwrap(),
        )
        .unwrap();
        let server = McpServer::new(
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext {
                impulse_dir: dir.path().to_path_buf(),
                execution_origin: ExecutionOrigin::Test,
                ..ToolContext::with_all_capabilities()
            },
        );
        let response = server
            .process_request(r#"{"method":"resources/read","params":{"uri":"impulse://genome"}}"#)
            .await;
        let content = &response["contents"][0];
        assert_eq!(content["mimeType"], "text/markdown");
        let text = content["text"].as_str().unwrap();
        assert!(
            text.contains("Use Rust") && text.contains("speed"),
            "{text}"
        );
        assert!(!text.contains("\"decisions\""), "served raw JSON: {text}");
        assert_eq!(
            resource_body("GENOME.md", r#"{"patterns":[]}"#.to_string()).1,
            "application/json"
        );
    }

    #[tokio::test]
    async fn test_mcp_resources_read_unknown_uri() {
        let response = test_server()
            .process_request(
                r#"{"method":"resources/read","params":{"uri":"impulse://nonexistent"}}"#,
            )
            .await;
        assert!(response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Unknown resource URI"));
    }

    #[tokio::test]
    async fn test_mcp_resources_read_missing_file() {
        let dir = tempfile::TempDir::new().unwrap();
        let impulse_dir = dir.path().to_path_buf();
        // Don't create GENOME.md — should get read error.

        let server = McpServer::new(
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext {
                impulse_dir,
                execution_origin: ExecutionOrigin::Test,
                ..ToolContext::with_all_capabilities()
            },
        );
        let response = server
            .process_request(r#"{"method":"resources/read","params":{"uri":"impulse://genome"}}"#)
            .await;
        assert!(response["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Failed to read"));
    }

    #[tokio::test]
    async fn test_mcp_resources_list_empty_dir() {
        let dir = tempfile::TempDir::new().unwrap();
        let server = McpServer::new(
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext {
                impulse_dir: dir.path().to_path_buf(),
                execution_origin: ExecutionOrigin::Test,
                ..ToolContext::with_all_capabilities()
            },
        );
        let response = server
            .process_request(r#"{"method":"resources/list"}"#)
            .await;
        assert_eq!(response["resources"].as_array().unwrap().len(), 0);
    }

    // ── JSON-RPC / MCP protocol ──────────────────────────────────────────

    const MODERN_META: &str = r#""_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}"#;

    fn probe_server() -> (McpServer, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let read_calls = Arc::new(AtomicUsize::new(0));
        let write_calls = Arc::new(AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        registry
            .register(Box::new(AdmissionProbe {
                id: "read_probe",
                capability: Capability::FileSystemRead,
                calls: read_calls.clone(),
            }))
            .unwrap();
        registry
            .register(Box::new(AdmissionProbe {
                id: "write_probe",
                capability: Capability::FileSystemWrite,
                calls: write_calls.clone(),
            }))
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let context = crate::handlers::build_remote_tool_context(
            temp.path(),
            &crate::state::Config::default(),
            ExecutionOrigin::Mcp,
            None,
        );
        (
            McpServer::new(Arc::new(registry), context),
            read_calls,
            write_calls,
        )
    }

    async fn rpc(server: &McpServer, line: &str) -> serde_json::Value {
        server
            .handle_line(line)
            .await
            .unwrap_or_else(|| panic!("expected a reply to {line}"))
    }

    #[tokio::test]
    async fn legacy_client_handshake_then_tools() {
        let server = test_server();
        let init = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
        )
        .await;
        assert_eq!(init["jsonrpc"], "2.0");
        assert_eq!(init["id"], 0);
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(init["result"]["serverInfo"]["name"], "impulse");
        assert!(init["result"]["capabilities"]["tools"].is_object());
        assert!(init["result"]["capabilities"]["resources"].is_object());

        assert!(server
            .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .await
            .is_none());

        let ping = rpc(&server, r#"{"jsonrpc":"2.0","id":"p","method":"ping"}"#).await;
        assert_eq!(
            ping,
            serde_json::json!({"jsonrpc":"2.0","id":"p","result":{}})
        );

        let list = rpc(&server, r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#).await;
        let tools = list["result"]["tools"].as_array().unwrap();
        assert!(!tools.is_empty());
        for tool in tools {
            assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
            assert!(tool.get("input_schema").is_none(), "{tool}");
            assert!(
                tool["_meta"]["dev.impulse/capabilities"].is_array(),
                "{tool}"
            );
        }
        let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted, "tools/list must be in a deterministic order");
        // Legacy results don't carry the 2026-07-28 fields.
        assert!(list["result"].get("resultType").is_none());

        let call = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"system_info","arguments":{}}}"#,
        )
        .await;
        assert_eq!(call["id"], 2);
        assert_eq!(call["result"]["isError"], false);
        let content = call["result"]["content"].as_array().unwrap();
        assert!(!content.is_empty());
        for item in content {
            assert_eq!(item["type"], "text", "MCP has no json content type: {item}");
        }
    }

    #[tokio::test]
    async fn initialize_with_an_unknown_revision_offers_the_newest_legacy_one() {
        let init = rpc(
            &test_server(),
            r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2099-01-01"}}"#,
        )
        .await;
        assert_eq!(
            init["result"]["protocolVersion"],
            protocol::LEGACY_VERSIONS[0]
        );
    }

    #[tokio::test]
    async fn modern_client_discovers_and_calls_without_a_handshake() {
        let server = test_server();
        let discover = rpc(
            &server,
            &format!(r#"{{"jsonrpc":"2.0","id":"d","method":"server/discover","params":{{{MODERN_META}}}}}"#),
        )
        .await;
        let result = &discover["result"];
        assert_eq!(discover["id"], "d");
        assert_eq!(result["resultType"], "complete");
        assert_eq!(
            result["supportedVersions"],
            serde_json::json!(protocol::supported_versions())
        );
        assert!(result["supportedVersions"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("2026-07-28")));
        assert!(result["capabilities"]["tools"].is_object());
        assert_eq!(
            result["_meta"][protocol::META_SERVER_INFO]["name"],
            "impulse"
        );
        assert!(result["ttlMs"].is_u64());
        assert_eq!(result["cacheScope"], "private");

        let list = rpc(
            &server,
            &format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{{{MODERN_META}}}}}"#
            ),
        )
        .await;
        assert_eq!(list["result"]["resultType"], "complete");
        assert!(list["result"]["ttlMs"].is_u64());
        assert!(!list["result"]["tools"].as_array().unwrap().is_empty());

        let call = rpc(
            &server,
            &format!(r#"{{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{{"name":"system_info","arguments":{{}},{MODERN_META}}}}}"#),
        )
        .await;
        assert_eq!(call["result"]["resultType"], "complete");
        assert_eq!(call["result"]["isError"], false);
        assert!(call["result"].get("ttlMs").is_none());

        // `ping` was removed in 2026-07-28.
        let ping = rpc(
            &server,
            &format!(r#"{{"jsonrpc":"2.0","id":3,"method":"ping","params":{{{MODERN_META}}}}}"#),
        )
        .await;
        assert_eq!(ping["error"]["code"], protocol::METHOD_NOT_FOUND);
    }

    #[tokio::test]
    async fn an_unsupported_version_is_refused_before_any_tool_runs() {
        let (server, read_calls, _) = probe_server();
        let response = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"read_probe","arguments":{},"_meta":{"io.modelcontextprotocol/protocolVersion":"2030-01-01"}}}"#,
        )
        .await;
        assert_eq!(
            response["error"]["code"],
            protocol::UNSUPPORTED_PROTOCOL_VERSION
        );
        assert_eq!(response["error"]["data"]["requested"], "2030-01-01");
        assert_eq!(read_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn tool_call_errors_split_between_protocol_errors_and_tool_results() {
        let (server, read_calls, write_calls) = probe_server();

        let unknown = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"no_such_tool"}}"#,
        )
        .await;
        assert_eq!(unknown["error"]["code"], protocol::INVALID_PARAMS);
        assert!(unknown.get("result").is_none());

        let no_name = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{}}"#,
        )
        .await;
        assert_eq!(no_name["error"]["code"], protocol::INVALID_PARAMS);

        let bad_args = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"read_probe","arguments":[]}}"#,
        )
        .await;
        assert_eq!(bad_args["error"]["code"], protocol::INVALID_PARAMS);
        assert_eq!(read_calls.load(Ordering::SeqCst), 0);

        // The MCP context lacks write access: the denial is a tool result the
        // model can read, and the tool never runs.
        let denied = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"write_probe","arguments":{}}}"#,
        )
        .await;
        assert_eq!(denied["result"]["isError"], true);
        assert!(denied["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Missing required capability"));
        assert_eq!(write_calls.load(Ordering::SeqCst), 0);

        let allowed = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"read_probe"}}"#,
        )
        .await;
        assert_eq!(allowed["result"]["isError"], false);
        assert_eq!(allowed["result"]["content"][0]["text"], "probe executed");
        assert_eq!(read_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn resources_over_json_rpc() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("config.json"), "{}").unwrap();
        let server = McpServer::new(
            Arc::new(ToolRegistry::with_defaults()),
            ToolContext {
                impulse_dir: dir.path().to_path_buf(),
                execution_origin: ExecutionOrigin::Test,
                ..ToolContext::with_all_capabilities()
            },
        );
        let list = rpc(
            &server,
            &format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"resources/list","params":{{{MODERN_META}}}}}"#
            ),
        )
        .await;
        assert_eq!(list["result"]["resources"][0]["uri"], "impulse://config");
        assert_eq!(list["result"]["resultType"], "complete");

        let read = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":2,"method":"resources/read","params":{"uri":"impulse://config"}}"#,
        )
        .await;
        assert_eq!(read["result"]["contents"][0]["text"], "{}");

        let unknown = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":3,"method":"resources/read","params":{"uri":"impulse://nope"}}"#,
        )
        .await;
        assert_eq!(unknown["error"]["code"], protocol::INVALID_PARAMS);

        let missing = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":"impulse://genome"}}"#,
        )
        .await;
        // A known resource whose file is absent doesn't exist for the
        // client (it isn't listed), which MCP answers with -32602.
        assert_eq!(missing["error"]["code"], protocol::INVALID_PARAMS);
        assert_eq!(missing["error"]["data"]["uri"], "impulse://genome");

        let templates = rpc(
            &server,
            &format!(
                r#"{{"jsonrpc":"2.0","id":6,"method":"resources/templates/list","params":{{{MODERN_META}}}}}"#
            ),
        )
        .await;
        assert_eq!(
            templates["result"]["resourceTemplates"],
            serde_json::json!([])
        );
        assert!(templates["result"]["ttlMs"].is_u64());

        let no_uri = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":5,"method":"resources/read"}"#,
        )
        .await;
        assert_eq!(no_uri["error"]["code"], protocol::INVALID_PARAMS);
    }

    /// A server with the context `mcp serve` builds for `<root>/.impulse`.
    fn served_project(root: &std::path::Path, config: &crate::state::Config) -> McpServer {
        let impulse_dir = root.join(".impulse");
        std::fs::create_dir_all(&impulse_dir).unwrap();
        McpServer::new(
            Arc::new(ToolRegistry::with_defaults()),
            crate::handlers::build_remote_tool_context(
                &impulse_dir,
                config,
                ExecutionOrigin::Mcp,
                None,
            ),
        )
    }

    #[tokio::test]
    async fn the_served_config_leaves_out_what_config_never_saves() {
        let root = tempfile::tempdir().unwrap();
        let server = served_project(root.path(), &crate::state::Config::default());
        std::fs::write(
            root.path().join(".impulse/config.json"),
            r#"{"log_level":"debug","impulse_agent_api_key":"sk-not-real-123","hand_written":"x"}"#,
        )
        .unwrap();
        let read = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{"uri":"impulse://config"}}"#,
        )
        .await;
        let text = read["result"]["contents"][0]["text"].as_str().unwrap();
        let served: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(served, serde_json::json!({"log_level": "debug"}), "{text}");
        assert!(!text.contains("sk-not-real-123"));

        std::fs::write(
            root.path().join(".impulse/config.json"),
            r#"{"impulse_agent_api_key":"sk-not-real-123","log_level":7}"#,
        )
        .unwrap();
        let invalid = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":2,"method":"resources/read","params":{"uri":"impulse://config"}}"#,
        )
        .await;
        assert_eq!(invalid["error"]["code"], protocol::INTERNAL_ERROR);
        assert!(
            !invalid.to_string().contains("sk-not-real-123"),
            "{invalid}"
        );
        let bare = server
            .process_request(r#"{"method":"resources/read","params":{"uri":"impulse://config"}}"#)
            .await;
        assert!(!bare.to_string().contains("sk-not-real-123"), "{bare}");
    }

    #[tokio::test]
    async fn resources_follow_the_servers_file_read_permissions() {
        let root = tempfile::tempdir().unwrap();
        // With the default read roots (the project and its .impulse) the
        // files are listed and readable, as before.
        let server = served_project(root.path(), &crate::state::Config::default());
        std::fs::write(root.path().join(".impulse/GENOME.md"), "# Decisions").unwrap();
        let list = server
            .process_request(r#"{"method":"resources/list"}"#)
            .await;
        assert_eq!(list["resources"][0]["uri"], "impulse://genome");

        // Read roots that leave out .impulse hide the files from clients,
        // as they do from every file-reading tool.
        let elsewhere = tempfile::tempdir().unwrap();
        let config = crate::state::Config {
            tool_execution_allowed_read_roots: vec![elsewhere.path().display().to_string()],
            ..crate::state::Config::default()
        };
        let server = served_project(root.path(), &config);
        let list = server
            .process_request(r#"{"method":"resources/list"}"#)
            .await;
        assert_eq!(list["resources"], serde_json::json!([]));
        let read = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{"uri":"impulse://genome"}}"#,
        )
        .await;
        assert_eq!(read["error"]["code"], protocol::INVALID_PARAMS);
        assert_eq!(read["error"]["data"]["uri"], "impulse://genome");
        assert!(read["error"]["message"]
            .as_str()
            .unwrap()
            .contains("outside this server's read permissions"));
        let bare = server
            .process_request(r#"{"method":"resources/read","params":{"uri":"impulse://genome"}}"#)
            .await;
        assert_eq!(bare["error"]["code"], protocol::INVALID_PARAMS);
        assert!(bare.get("contents").is_none());

        // So does a context without the filesystem_read capability.
        let mut server = served_project(root.path(), &crate::state::Config::default());
        server
            .ctx
            .allowed_capabilities
            .remove(&Capability::FileSystemRead);
        let list = server
            .process_request(r#"{"method":"resources/list"}"#)
            .await;
        assert_eq!(list["resources"], serde_json::json!([]));
        let bare = server
            .process_request(r#"{"method":"resources/read","params":{"uri":"impulse://genome"}}"#)
            .await;
        assert_eq!(bare["error"]["code"], protocol::INVALID_PARAMS);
        let read = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":2,"method":"resources/read","params":{"uri":"impulse://genome"}}"#,
        )
        .await;
        assert_eq!(read["error"]["code"], protocol::INVALID_PARAMS);
        assert!(read.get("result").is_none(), "{read}");
    }

    /// A client sees one view of the configuration, whichever way it asks:
    /// the resource and `config_get` agree, and `file_read` won't hand over
    /// the file itself, which would carry what the view leaves out.
    #[tokio::test]
    async fn a_client_gets_one_view_of_config_and_never_the_raw_file() {
        let root = tempfile::tempdir().unwrap();
        let server = served_project(root.path(), &crate::state::Config::default());
        let config_path = root.path().join(".impulse/config.json");
        std::fs::write(
            &config_path,
            serde_json::json!({
                "log_level": "debug",
                "context_injection_min_score": 0.6,
                "impulse_agent_api_key": "sk-not-real-123",
                "conflict_webhook_url": "https://hooks.example.com/T0/B0/hook-secret",
                "model_endpoints": {
                    "profiles": {
                        "local": {
                            "protocol": "openai_chat",
                            "base_url": "https://me:pw-secret@llm.example.com/v1",
                            "auth": { "kind": "bearer_env", "env": "LLM_KEY" },
                            "model": "m"
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let secrets = ["sk-not-real-123", "hook-secret", "pw-secret"];

        let read = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{"uri":"impulse://config"}}"#,
        )
        .await;
        let text = read["result"]["contents"][0]["text"].as_str().unwrap();
        let served: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(
            served["context_injection_min_score"],
            serde_json::json!(0.6)
        );
        assert_eq!(
            served["model_endpoints"]["profiles"]["local"]["base_url"],
            "https://llm.example.com/v1"
        );

        let tool = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"config_get","arguments":{}}}"#,
        )
        .await;
        assert_eq!(tool["result"]["isError"], false, "{tool}");
        assert_eq!(tool["result"]["structuredContent"]["config"], served);

        let key = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"config_get","arguments":{"key":"impulse_agent_api_key"}}}"#,
        )
        .await;
        assert_eq!(key["result"]["structuredContent"]["found"], false, "{key}");

        let raw = rpc(
            &server,
            &serde_json::json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": {"name": "file_read", "arguments": {"path": config_path}}
            })
            .to_string(),
        )
        .await;
        assert_eq!(raw["result"]["isError"], true, "{raw}");

        for reply in [&read, &tool, &key, &raw] {
            for secret in secrets {
                assert!(!reply.to_string().contains(secret), "{secret} in {reply}");
            }
        }
    }

    /// A config.json that is a symlink out of the read roots is neither
    /// listed nor read.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_config_symlinked_outside_the_roots_is_not_served() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("config.json");
        std::fs::write(&target, r#"{"log_level":"outside-value"}"#).unwrap();
        let server = served_project(root.path(), &crate::state::Config::default());
        std::os::unix::fs::symlink(&target, root.path().join(".impulse/config.json")).unwrap();

        let list = server
            .process_request(r#"{"method":"resources/list"}"#)
            .await;
        assert_eq!(list["resources"], serde_json::json!([]), "{list}");
        let read = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{"uri":"impulse://config"}}"#,
        )
        .await;
        assert_eq!(read["error"]["code"], protocol::INVALID_PARAMS);
        assert!(!read.to_string().contains("outside-value"));
    }

    #[tokio::test]
    async fn unknown_methods_and_bare_lines() {
        let server = test_server();
        let unknown = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":1,"method":"prompts/list"}"#,
        )
        .await;
        assert_eq!(unknown["error"]["code"], protocol::METHOD_NOT_FOUND);
        assert_eq!(unknown["id"], 1);

        // The older Impulse shape is still answered as before through the
        // same entry point the transports use.
        let bare = rpc(&server, r#"{"method":"tools/list"}"#).await;
        assert!(bare.get("jsonrpc").is_none());
        assert!(bare["tools"][0]["input_schema"].is_object());
    }

    #[tokio::test]
    async fn initialize_stays_a_handshake_result_even_with_modern_metadata() {
        let init = rpc(
            &test_server(),
            &format!(
                r#"{{"jsonrpc":"2.0","id":0,"method":"initialize","params":{{"protocolVersion":"2025-11-25",{MODERN_META}}}}}"#
            ),
        )
        .await;
        assert_eq!(init["result"]["protocolVersion"], "2025-11-25");
        assert!(init["result"].get("resultType").is_none());
        assert!(init["result"].get("_meta").is_none());
    }

    #[tokio::test]
    async fn null_arguments_are_no_arguments() {
        let (server, read_calls, _) = probe_server();
        let call = rpc(
            &server,
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"read_probe","arguments":null}}"#,
        )
        .await;
        assert_eq!(call["result"]["isError"], false);
        assert_eq!(read_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn tcp_connections_speak_json_rpc_and_skip_notifications() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = Arc::new(test_server());
        let serving = tokio::spawn({
            let server = server.clone();
            async move { server.serve_listener(listener).await }
        });

        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut lines = tokio::io::BufReader::new(reader).lines();
        writer
            .write_all(
                concat!(
                    r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                    "\n",
                    r#"{"jsonrpc":"2.0","id":"t","method":"tools/list"}"#,
                    "\n",
                    r#"{"method":"tools/list"}"#,
                    "\n",
                )
                .as_bytes(),
            )
            .await
            .unwrap();

        let first: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(first["jsonrpc"], "2.0");
        assert_eq!(first["id"], "t", "the notification must get no reply");
        assert!(first["result"]["tools"].is_array());

        let second: serde_json::Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert!(second.get("jsonrpc").is_none());
        assert!(second["tools"].is_array());

        serving.abort();
    }
}
