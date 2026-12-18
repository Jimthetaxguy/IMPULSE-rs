//! MCP wire protocol: JSON-RPC 2.0 framing and protocol-version handling.
//!
//! Everything that depends on the MCP specification revision lives here, so a
//! future revision changes this module and its tests rather than the tool and
//! resource handlers in [`super::server`].
//!
//! The server is *dual-era* in the specification's terms:
//!
//! * **Modern** (`2026-07-28`): there is no handshake. Every request names its
//!   protocol version in `params._meta["io.modelcontextprotocol/protocolVersion"]`,
//!   an unsupported version gets `UnsupportedProtocolVersionError` (`-32022`)
//!   listing the supported versions, `server/discover` describes the server,
//!   and every result carries `resultType: "complete"`.
//! * **Legacy** (`2025-11-25` and earlier): the client opens with
//!   `initialize`, and later requests carry no version metadata.
//!
//! A line without a `"jsonrpc"` member is neither: it is the older Impulse
//! JSON-line shape (`{"method": "tools/list"}` answered with a bare result or
//! `{"error": ...}`), kept so existing callers do not break.

use serde_json::{json, Map, Value};

/// The modern protocol revisions this server serves statelessly.
pub const MODERN_VERSIONS: &[&str] = &["2026-07-28"];

/// Handshake-based revisions this server negotiates through `initialize`,
/// newest first. The first entry is offered when a client asks for a revision
/// this server does not know.
pub const LEGACY_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// `_meta` key that carries a modern request's protocol version.
pub const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
/// `_meta` key that carries the server's identity on modern results.
pub const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;
/// `UnsupportedProtocolVersionError` in the 2026-07-28 revision.
pub const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;

/// How long a client may cache list, read and discover results. The tool
/// set only changes when the server restarts, but resources such as
/// `LIVE_STATE.json` change often, so the hint stays short.
pub const CACHE_TTL_MS: u64 = 5_000;

/// The versions a client may name in request `_meta`, as advertised by
/// `server/discover` and in `UnsupportedProtocolVersionError`. Legacy
/// revisions are reached only through `initialize`, so they are not listed:
/// a client told to pick from this list must not pick one it would then be
/// refused.
pub fn supported_versions() -> Vec<&'static str> {
    MODERN_VERSIONS.to_vec()
}

/// The `_meta` key that 2026-07-28 requests must carry with the client's
/// capabilities.
pub const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";

/// Which revision family a JSON-RPC request is served under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Era {
    /// The request named a supported modern version in `_meta`.
    Modern(String),
    /// The request named no version: a handshake-era client.
    Legacy,
}

/// A JSON-RPC error with the code and message to send.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }

    fn to_value(&self) -> Value {
        let mut error = json!({ "code": self.code, "message": self.message });
        if let Some(data) = &self.data {
            error["data"] = data.clone();
        }
        error
    }
}

/// A well-formed JSON-RPC request this server should answer.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcRequest {
    pub id: Value,
    pub method: String,
    /// `params`, or an empty object when the request sent none.
    pub params: Value,
    pub era: Era,
}

/// What one line of input turned out to be.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    /// The older Impulse JSON-line shape: no `"jsonrpc"` member.
    Bare(Value),
    /// A JSON-RPC request to answer.
    Request(RpcRequest),
    /// A JSON-RPC notification, which gets no reply.
    Notification,
    /// A line that gets an error reply without reaching a handler.
    Reject(Value),
}

/// Classify one input line.
pub fn parse_line(line: &str) -> Incoming {
    // A blank line is not a message; answering it would only add noise.
    if line.trim().is_empty() {
        return Incoming::Notification;
    }
    let value: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(err) => {
            return Incoming::Reject(error_response(
                Value::Null,
                &RpcError::new(PARSE_ERROR, format!("Parse error: {err}")),
            ))
        }
    };
    let Some(object) = value.as_object() else {
        // JSON-RPC batches were removed from MCP in 2025-06-18; anything that
        // is not one object is not a request.
        return Incoming::Reject(error_response(
            Value::Null,
            &RpcError::new(INVALID_REQUEST, "Request must be a single JSON object"),
        ));
    };
    let Some(version) = object.get("jsonrpc") else {
        return Incoming::Bare(value);
    };
    // A response the client sends back (it has no method) needs no answer;
    // this server never sends requests, so there is nothing to match it to.
    if !object.contains_key("method")
        && (object.contains_key("result") || object.contains_key("error"))
    {
        return Incoming::Notification;
    }
    // MCP request ids are strings or integers. A null or malformed id can't
    // be echoed safely, so it is answered with a null id.
    let id = match object.get("id") {
        None => None,
        Some(id @ Value::String(_)) => Some(id.clone()),
        Some(id @ Value::Number(n)) if n.is_i64() || n.is_u64() => Some(id.clone()),
        Some(_) => {
            return Incoming::Reject(error_response(
                Value::Null,
                &RpcError::new(INVALID_REQUEST, "Request id must be a string or an integer"),
            ))
        }
    };
    let reject = |error: RpcError| match &id {
        // Errors are never sent for notifications.
        None => Incoming::Notification,
        Some(id) => Incoming::Reject(error_response(id.clone(), &error)),
    };
    if version != "2.0" {
        return reject(RpcError::new(INVALID_REQUEST, "jsonrpc must be \"2.0\""));
    }
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return reject(RpcError::new(INVALID_REQUEST, "Request has no method"));
    };
    let params = match object.get("params") {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(params @ Value::Object(_)) => params.clone(),
        Some(_) => return reject(RpcError::invalid_params("params must be an object")),
    };
    let Some(id) = id else {
        return Incoming::Notification;
    };
    let era = match params
        .get("_meta")
        .and_then(|meta| meta.get(META_PROTOCOL_VERSION))
    {
        None => Era::Legacy,
        Some(Value::String(requested)) if MODERN_VERSIONS.contains(&requested.as_str()) => {
            // 2026-07-28 makes client capabilities a required request field.
            let capabilities = params
                .get("_meta")
                .and_then(|meta| meta.get(META_CLIENT_CAPABILITIES));
            if !matches!(capabilities, Some(Value::Object(_))) {
                return Incoming::Reject(error_response(
                    id,
                    &RpcError::invalid_params(format!(
                        "_meta must carry {META_CLIENT_CAPABILITIES} as an object"
                    )),
                ));
            }
            Era::Modern(requested.clone())
        }
        Some(requested) => {
            return Incoming::Reject(error_response(id, &unsupported_version(requested)));
        }
    };
    Incoming::Request(RpcRequest {
        id,
        method: method.to_string(),
        params,
        era,
    })
}

/// `UnsupportedProtocolVersionError` for a requested version.
pub fn unsupported_version(requested: &Value) -> RpcError {
    RpcError {
        code: UNSUPPORTED_PROTOCOL_VERSION,
        message: "Unsupported protocol version".to_string(),
        data: Some(json!({
            "supported": supported_versions(),
            "requested": requested,
        })),
    }
}

/// The revision an `initialize` request settles on: the client's own when it
/// is a supported legacy revision, otherwise the newest legacy revision.
pub fn negotiate_legacy(requested: Option<&str>) -> &'static str {
    requested
        .and_then(|requested| {
            LEGACY_VERSIONS
                .iter()
                .find(|version| **version == requested)
        })
        .copied()
        .unwrap_or(LEGACY_VERSIONS[0])
}

/// The server's self-reported identity.
pub fn server_info() -> Value {
    json!({ "name": "impulse", "version": env!("CARGO_PKG_VERSION") })
}

/// Fields a modern result carries: `resultType` and the server's identity.
/// `cacheable` results also carry the 2026-07-28 caching hints.
pub fn decorate_modern(mut result: Value, cacheable: bool) -> Value {
    if let Some(object) = result.as_object_mut() {
        object.insert("resultType".into(), json!("complete"));
        let meta = object
            .entry("_meta")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(meta) = meta.as_object_mut() {
            meta.insert(META_SERVER_INFO.into(), server_info());
        }
        if cacheable {
            object.insert("ttlMs".into(), json!(CACHE_TTL_MS));
            // Resources include local config and session history, so shared
            // intermediaries must not cache them.
            object.insert("cacheScope".into(), json!("private"));
        }
    }
    result
}

pub fn result_response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

pub fn error_response(id: Value, error: &RpcError) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": error.to_value() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(line: &str) -> RpcRequest {
        match parse_line(line) {
            Incoming::Request(request) => request,
            other => panic!("expected a request, got {other:?}"),
        }
    }

    fn rejected(line: &str) -> Value {
        match parse_line(line) {
            Incoming::Reject(response) => response,
            other => panic!("expected a rejection, got {other:?}"),
        }
    }

    #[test]
    fn a_line_without_jsonrpc_keeps_the_impulse_shape() {
        assert_eq!(
            parse_line(r#"{"method":"tools/list"}"#),
            Incoming::Bare(json!({"method": "tools/list"}))
        );
    }

    #[test]
    fn a_request_without_version_metadata_is_legacy() {
        let request = request(r#"{"jsonrpc":"2.0","id":7,"method":"tools/list"}"#);
        assert_eq!(request.id, json!(7));
        assert_eq!(request.era, Era::Legacy);
        assert_eq!(request.params, json!({}));
    }

    #[test]
    fn a_request_naming_a_modern_version_is_modern() {
        let request = request(
            r#"{"jsonrpc":"2.0","id":"a","method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientCapabilities":{}}}}"#,
        );
        assert_eq!(request.era, Era::Modern("2026-07-28".into()));
    }

    #[test]
    fn a_modern_request_without_client_capabilities_is_malformed() {
        let response = rejected(
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}"#,
        );
        assert_eq!(response["id"], json!(5));
        assert_eq!(response["error"]["code"], json!(INVALID_PARAMS));
    }

    #[test]
    fn the_advertised_versions_are_the_ones_request_metadata_may_name() {
        // A client picks from `supportedVersions`; listing a revision that
        // request metadata then refuses would send it round in circles.
        for version in supported_versions() {
            let line = format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{{"_meta":{{"{META_PROTOCOL_VERSION}":"{version}","{META_CLIENT_CAPABILITIES}":{{}}}}}}}}"#
            );
            assert!(
                matches!(parse_line(&line), Incoming::Request(_)),
                "{version}"
            );
        }
        for version in LEGACY_VERSIONS {
            assert!(!supported_versions().contains(version));
        }
    }

    #[test]
    fn blank_lines_and_client_responses_get_no_reply() {
        assert_eq!(parse_line(""), Incoming::Notification);
        assert_eq!(parse_line("   \t"), Incoming::Notification);
        assert_eq!(
            parse_line(r#"{"jsonrpc":"2.0","id":9,"result":{}}"#),
            Incoming::Notification
        );
        assert_eq!(
            parse_line(r#"{"jsonrpc":"2.0","id":9,"error":{"code":-1,"message":"x"}}"#),
            Incoming::Notification
        );
    }

    #[test]
    fn null_params_are_absent_params_and_ids_must_be_integers_or_strings() {
        let request = request(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":null}"#);
        assert_eq!(request.params, json!({}));

        let fractional = rejected(r#"{"jsonrpc":"2.0","id":1.5,"method":"tools/list"}"#);
        assert_eq!(fractional["error"]["code"], json!(INVALID_REQUEST));
        assert_eq!(fractional["id"], Value::Null);

        assert_eq!(
            request_id(r#"{"jsonrpc":"2.0","id":-3,"method":"tools/list"}"#),
            json!(-3)
        );
    }

    fn request_id(line: &str) -> Value {
        request(line).id
    }

    #[test]
    fn an_unknown_version_is_rejected_with_the_supported_list() {
        let response = rejected(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"1900-01-01"}}}"#,
        );
        assert_eq!(response["id"], json!(1));
        assert_eq!(
            response["error"]["code"],
            json!(UNSUPPORTED_PROTOCOL_VERSION)
        );
        assert_eq!(response["error"]["data"]["requested"], json!("1900-01-01"));
        assert_eq!(
            response["error"]["data"]["supported"],
            json!(supported_versions())
        );
    }

    #[test]
    fn a_legacy_version_in_request_metadata_is_rejected_not_served_statelessly() {
        // A handshake-era revision names itself in `initialize`, never in
        // per-request metadata, so serving it statelessly would be guessing.
        let response = rejected(
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2025-06-18"}}}"#,
        );
        assert_eq!(
            response["error"]["code"],
            json!(UNSUPPORTED_PROTOCOL_VERSION)
        );
    }

    #[test]
    fn notifications_get_no_reply_even_when_malformed() {
        assert_eq!(
            parse_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#),
            Incoming::Notification
        );
        assert_eq!(
            parse_line(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":[]}"#),
            Incoming::Notification
        );
        assert_eq!(
            parse_line(r#"{"jsonrpc":"1.0","method":"x"}"#),
            Incoming::Notification
        );
    }

    #[test]
    fn malformed_lines_get_errors_with_the_right_codes() {
        let parse = rejected("{not json");
        assert_eq!(parse["error"]["code"], json!(PARSE_ERROR));
        assert_eq!(parse["id"], Value::Null);

        let batch = rejected(r#"[{"jsonrpc":"2.0","id":1,"method":"tools/list"}]"#);
        assert_eq!(batch["error"]["code"], json!(INVALID_REQUEST));

        let bad_id = rejected(r#"{"jsonrpc":"2.0","id":{"x":1},"method":"tools/list"}"#);
        assert_eq!(bad_id["error"]["code"], json!(INVALID_REQUEST));
        assert_eq!(bad_id["id"], Value::Null);

        let no_method = rejected(r#"{"jsonrpc":"2.0","id":3}"#);
        assert_eq!(no_method["error"]["code"], json!(INVALID_REQUEST));
        assert_eq!(no_method["id"], json!(3));

        let bad_params = rejected(r#"{"jsonrpc":"2.0","id":4,"method":"tools/list","params":[1]}"#);
        assert_eq!(bad_params["error"]["code"], json!(INVALID_PARAMS));
    }

    #[test]
    fn initialize_negotiates_a_legacy_revision() {
        assert_eq!(negotiate_legacy(Some("2025-06-18")), "2025-06-18");
        assert_eq!(negotiate_legacy(Some("2024-11-05")), "2024-11-05");
        assert_eq!(negotiate_legacy(Some("2099-01-01")), LEGACY_VERSIONS[0]);
        assert_eq!(negotiate_legacy(Some("2026-07-28")), LEGACY_VERSIONS[0]);
        assert_eq!(negotiate_legacy(None), LEGACY_VERSIONS[0]);
    }

    #[test]
    fn modern_results_carry_result_type_server_info_and_cache_hints() {
        let result = decorate_modern(json!({"tools": []}), true);
        assert_eq!(result["resultType"], json!("complete"));
        assert_eq!(result["_meta"][META_SERVER_INFO]["name"], json!("impulse"));
        assert_eq!(result["ttlMs"], json!(CACHE_TTL_MS));
        assert_eq!(result["cacheScope"], json!("private"));

        let call = decorate_modern(json!({"content": []}), false);
        assert_eq!(call["resultType"], json!("complete"));
        assert!(call.get("ttlMs").is_none());
        assert!(call.get("cacheScope").is_none());
    }
}
