//! The view of `config.json` that may be shown to a tool caller.
//!
//! An MCP or voice client reads configuration through the `config_get` tool
//! and the MCP `impulse://config` resource. Both serve this view, never the
//! file as it stands, because the file can hold more than configuration:
//!
//! - `impulse_agent_api_key` is never written by Impulse but may be written
//!   in by hand. `Config` reads it and never writes it, so it is left out,
//!   together with every key `Config` doesn't know.
//! - `model_endpoints` and `blackboard` are kept as raw JSON in `Config`, so
//!   a typo or an extra nested field would pass through. Each is parsed into
//!   its own type and served as that type writes it; a section that doesn't
//!   parse is left out.
//! - `role_grants` is raw JSON too. It is shown only when it parses as a
//!   policy, which refuses unknown fields, and each credential reference name
//!   is shown as `[redacted]`, since a token pasted there would fit.
//! - `conflict_webhook_url` usually carries its secret in the URL itself
//!   (a Slack or Discord webhook), so only whether it is set is shown.
//! - `external_mcp_servers` are command lines, which can carry a token as an
//!   argument, so only how many there are is shown.
//! - In any string, each `scheme://` URL keeps its scheme, host and path:
//!   a query or fragment is replaced by `[redacted]`, and a URL holding an
//!   `@` anywhere (a user name or password, or one that can't be told apart
//!   from one) is redacted after its scheme.
//!
//! A top-level value that is a number, string, boolean or list of those is
//! served as the file writes it, so `0.6` stays `0.6`; an object or a list
//! holding objects is served as `Config` writes it, so a field nested inside
//! it that `Config` doesn't know is left out. Keys the file doesn't set stay
//! out, so a short config is served short.

use serde_json::{Map, Value};

/// What [`shareable_config`] shows in place of a set webhook URL.
pub const REDACTED: &str = "[redacted]";

/// The parts of `raw` that may be shown to a tool caller, as described in
/// the module docs. `None` when `raw` isn't valid configuration: a file that
/// doesn't parse is not shown at all, since nothing in it can be checked.
pub fn shareable_config(raw: &str) -> Option<Map<String, Value>> {
    let Value::Object(written) = serde_json::from_str(raw).ok()? else {
        return None;
    };
    let config: super::Config = serde_json::from_str(raw).ok()?;
    let Value::Object(saved) = serde_json::to_value(&config).ok()? else {
        return None;
    };

    let mut shown = Map::new();
    for (key, value) in written {
        let Some(typed) = saved.get(&key) else {
            continue;
        };
        let value = match key.as_str() {
            "model_endpoints" => {
                match serde_json::from_value::<crate::model_endpoint::ModelEndpointConfig>(value)
                    .ok()
                    .and_then(|section| serde_json::to_value(section).ok())
                {
                    Some(section) => section,
                    None => continue,
                }
            }
            "blackboard" => match crate::blackboard::BlackboardConfig::from_section(&value)
                .ok()
                .and_then(|section| serde_json::to_value(section).ok())
            {
                Some(section) => section,
                None => continue,
            },
            // Parsing refuses any field it doesn't know, so what passes holds
            // no stray value; the credential names are shown only as a count.
            "role_grants" => match impulse_ops::role_grant::RoleGrantPolicy::from_section(&value) {
                Ok(_) => redact_credential_refs(value),
                Err(_) => continue,
            },
            "conflict_webhook_url" => match typed {
                Value::Null => Value::Null,
                _ => Value::String(REDACTED.to_string()),
            },
            "external_mcp_servers" => match typed {
                Value::Array(servers) => Value::Array(
                    servers
                        .iter()
                        .map(|_| Value::String(REDACTED.to_string()))
                        .collect(),
                ),
                other => other.clone(),
            },
            _ if is_plain(&value) => value,
            _ => typed.clone(),
        };
        shown.insert(key, without_url_credentials(value));
    }
    Some(shown)
}

/// A `role_grants` section with each credential reference name replaced by
/// [`REDACTED`]. The names are meant to be provider keys, but a token pasted
/// there by mistake fits the same characters, so only how many there are is
/// shown.
fn redact_credential_refs(mut section: Value) -> Value {
    if let Some(roles) = section.get_mut("roles").and_then(Value::as_object_mut) {
        for entry in roles.values_mut() {
            if let Some(Value::Array(references)) = entry.get_mut("credential_refs") {
                for reference in references.iter_mut() {
                    *reference = Value::String(REDACTED.to_string());
                }
            }
        }
    }
    section
}

/// A scalar, or a list holding only scalars.
fn is_plain(value: &Value) -> bool {
    match value {
        Value::Object(_) => false,
        Value::Array(items) => items
            .iter()
            .all(|item| !matches!(item, Value::Object(_) | Value::Array(_))),
        _ => true,
    }
}

/// `value` with a user name or password removed from every URL in it.
fn without_url_credentials(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(strip_userinfo(&text)),
        Value::Array(items) => {
            Value::Array(items.into_iter().map(without_url_credentials).collect())
        }
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (key, without_url_credentials(value)))
                .collect(),
        ),
        other => other,
    }
}

/// `text` with what a URL may carry as a secret removed: for each
/// `scheme://` in it, the URL (up to the next whitespace) keeps its scheme,
/// host and path, a query or fragment becomes `[redacted]`, and a URL with an
/// `@` anywhere becomes `scheme://[redacted]`. The rest of the string is kept
/// byte for byte, so a URL isn't otherwise normalized.
fn strip_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme_end) = rest.find("://") {
        let after = scheme_end + 3;
        out.push_str(&rest[..after]);
        let tail = &rest[after..];
        let url_len = tail.find(char::is_whitespace).unwrap_or(tail.len());
        let url = &tail[..url_len];
        if url.contains('@') {
            out.push_str(REDACTED);
        } else if let Some(cut) = url.find(['?', '#']) {
            out.push_str(&url[..=cut]);
            out.push_str(REDACTED);
        } else {
            out.push_str(url);
        }
        rest = &tail[url_len..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn shown(config: Value) -> Value {
        Value::Object(shareable_config(&config.to_string()).expect("valid config"))
    }

    #[test]
    fn keys_config_never_saves_or_doesnt_know_are_left_out() {
        let view = shown(json!({
            "impulse_agent_api_key": "sk-hand-written",
            "not_a_setting": "kept-secret",
            "log_level": "debug",
        }));
        assert_eq!(view, json!({ "log_level": "debug" }));
    }

    #[test]
    fn plain_values_are_served_as_written() {
        let view = shown(json!({ "context_injection_min_score": 0.6 }));
        assert_eq!(view, json!({ "context_injection_min_score": 0.6 }));
        let text = serde_json::to_string(&view).unwrap();
        assert!(text.contains("0.6") && !text.contains("0.600000"), "{text}");
    }

    #[test]
    fn model_endpoints_are_served_as_their_type_writes_them() {
        let view = shown(json!({
            "model_endpoints": {
                "profiles": {
                    "local": {
                        "protocol": "openai_chat",
                        "base_url": "https://user:hunter2@llm.example.com/v1",
                        "auth": { "kind": "bearer_env", "env": "LLM_KEY" },
                        "model": "m",
                    }
                },
                "roles": { "ion": "local" },
            }
        }));
        let profile = &view["model_endpoints"]["profiles"]["local"];
        assert_eq!(profile["base_url"], "https://[redacted]");
        assert_eq!(profile["auth"]["env"], "LLM_KEY");
        assert!(!view.to_string().contains("hunter2"));
    }

    #[test]
    fn a_section_with_a_field_its_type_doesnt_know_is_left_out() {
        let view = shown(json!({
            "log_level": "info",
            "model_endpoints": { "profiles": {}, "api_key": "sk-nested" },
            "blackboard": { "spill_threshold_bytes": 4096, "token": "nested-secret" },
        }));
        assert_eq!(view, json!({ "log_level": "info" }));
    }

    #[test]
    fn a_valid_blackboard_section_is_served() {
        let view = shown(json!({ "blackboard": { "spill_threshold_bytes": 8192 } }));
        assert_eq!(view["blackboard"]["spill_threshold_bytes"], 8192);
    }

    #[test]
    fn role_grants_are_served_only_when_they_parse_as_a_policy() {
        let policy = json!({ "roles": { "builder": {
            "tool_capabilities": ["filesystem_read"],
            "credential_refs": ["ghp_looks_like_a_token", "github-token"]
        } } });
        let view = shown(json!({ "role_grants": policy }));
        assert_eq!(
            view["role_grants"],
            json!({ "roles": { "builder": {
                "tool_capabilities": ["filesystem_read"],
                "credential_refs": [REDACTED, REDACTED]
            } } })
        );
        assert!(!view.to_string().contains("ghp_"));
        let view = shown(json!({
            "log_level": "info",
            "role_grants": { "roles": { "builder": { "token": "nested-secret" } } },
        }));
        assert_eq!(view, json!({ "log_level": "info" }));
    }

    #[test]
    fn a_webhook_url_shows_only_that_it_is_set() {
        let view =
            shown(json!({ "conflict_webhook_url": "https://hooks.example.com/T0/B0/secret" }));
        assert_eq!(view, json!({ "conflict_webhook_url": REDACTED }));
        let view = shown(json!({ "conflict_webhook_url": null }));
        assert_eq!(view, json!({ "conflict_webhook_url": null }));
    }

    #[test]
    fn credentials_are_removed_from_any_url() {
        let view = shown(json!({ "retrieval_ollama_url": "http://me:pw@localhost:11434" }));
        assert_eq!(view, json!({ "retrieval_ollama_url": "http://[redacted]" }));
        let view = shown(json!({ "retrieval_ollama_url": "http://localhost:11434/?api_key=sk-q" }));
        assert_eq!(
            view,
            json!({ "retrieval_ollama_url": "http://localhost:11434/?[redacted]" })
        );
        assert_eq!(strip_userinfo("http://u:pa/ss-x@h:1"), "http://[redacted]");
        assert_eq!(strip_userinfo("http://h/p#frag"), "http://h/p#[redacted]");
        assert_eq!(
            strip_userinfo("see https://a.example/x then https://u:pw@b.example ok"),
            "see https://a.example/x then https://[redacted] ok"
        );
        assert_eq!(strip_userinfo("no url here"), "no url here");
        assert_eq!(strip_userinfo("ünï://é@ü/ö"), "ünï://[redacted]");
    }

    #[test]
    fn mcp_server_command_lines_show_only_their_count() {
        let view = shown(json!({ "external_mcp_servers": ["npx srv --token sk-cmd", "other"] }));
        assert_eq!(
            view,
            json!({ "external_mcp_servers": [REDACTED, REDACTED] })
        );
    }

    #[test]
    fn a_query_in_an_endpoint_url_is_redacted() {
        let view = shown(json!({
            "model_endpoints": { "profiles": { "p": {
                "protocol": "openai_chat",
                "base_url": "https://h.example/v1?key=sk-query",
                "auth": { "kind": "none" },
                "model": "m",
            } } }
        }));
        assert_eq!(
            view["model_endpoints"]["profiles"]["p"]["base_url"],
            "https://h.example/v1?[redacted]"
        );
    }

    #[test]
    fn invalid_configuration_is_not_shown() {
        assert!(shareable_config("not json").is_none());
        assert!(shareable_config("[1, 2]").is_none());
        assert!(shareable_config(r#"{"log_level": 5}"#).is_none());
    }
}
