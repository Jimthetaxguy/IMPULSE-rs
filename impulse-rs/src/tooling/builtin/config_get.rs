//! Config reader tool — read Impulse configuration
//!
//! Allows agents to inspect the Impulse config (injection mode,
//! stewardship settings, retrieval config, etc.) without parsing
//! config.json manually. It returns the shareable view from
//! `state::config_view`, never the file as it stands, so a hand-written API
//! key, an unknown key or a password in a URL is not shown.

use async_trait::async_trait;

use crate::tooling::error::ToolError;
use crate::tooling::traits::*;

/// Read Impulse configuration, optionally filtered by key.
pub struct ConfigGetTool;

#[async_trait]
impl DynamicTool for ConfigGetTool {
    fn id(&self) -> &str {
        "config_get"
    }

    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            id: "config_get".into(),
            name: "Config Get".into(),
            description: "Read Impulse configuration values".into(),
            version: "0.1.0".into(),
            category: ToolCategory::System,
            params: vec![
                ToolParam {
                    name: "key".into(),
                    description: "Specific config key to read (omit for all config)".into(),
                    param_type: ParamType::String,
                    required: false,
                    default: None,
                },
                ToolParam {
                    name: "impulse_dir".into(),
                    description: "Path to .impulse directory (default: .impulse)".into(),
                    param_type: ParamType::FilePath,
                    required: false,
                    default: None,
                },
            ],
        }
    }

    fn validate_params(&self, _params: &serde_json::Value) -> Result<(), ToolError> {
        Ok(())
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        // Without an explicit `impulse_dir`, the session's own directory: a
        // relative `.impulse` named whatever directory the process ran from.
        let impulse_dir = params
            .get("impulse_dir")
            .and_then(|v| v.as_str())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| ctx.impulse_dir.clone());
        let key = params.get("key").and_then(|v| v.as_str());

        let config_path = impulse_dir.join("config.json");

        if !config_path.exists() {
            return Ok(ToolResult::json(serde_json::json!({
                "exists": false,
                "config": null,
                "message": "No config.json found — using defaults"
            })));
        }

        // The sandbox checked `impulse_dir`, not this file inside it: a
        // config.json symlinked out of an allowed root would be followed.
        // Resolve once and read the path that was checked. Only the roots
        // count here, not the refusal of a raw config.json that read tools
        // give remote callers: what this tool returns is the shareable view.
        let config_path = crate::tooling::secure_resolve(&config_path);
        if !ctx.is_path_in_roots(&config_path, false) {
            return Err(ToolError::PathNotAllowed(config_path.display().to_string()));
        }
        let content = std::fs::read_to_string(&config_path)
            .map_err(|e| ToolError::ExecutionFailed(format!("Failed to read config: {}", e)))?;

        // Never the file as it stands: a hand-written API key, unknown keys
        // and URL credentials are left out (see `state::config_view`).
        let config = crate::state::config_view::shareable_config(&content)
            .map(serde_json::Value::Object)
            .ok_or_else(|| {
                ToolError::ExecutionFailed(
                    "config.json is not valid Impulse configuration, so it is not shown".into(),
                )
            })?;

        if let Some(k) = key {
            // Return specific key
            let value = config.get(k);
            Ok(ToolResult::json(serde_json::json!({
                "exists": true,
                "key": k,
                "value": value,
                "found": value.is_some(),
            })))
        } else {
            // Return full config
            Ok(ToolResult::json(serde_json::json!({
                "exists": true,
                "config": config,
            })))
        }
    }

    fn required_capabilities(&self) -> Vec<Capability> {
        vec![Capability::FileSystemRead]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Path audit: the sandbox checked `impulse_dir`, so a config.json inside an
    /// allowed root that is a symlink to a file outside was followed.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_a_symlinked_config_pointing_outside_the_roots_is_refused() {
        let allowed = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret");
        std::fs::write(&secret, "{\"stolen\": true}\n").unwrap();
        std::os::unix::fs::symlink(&secret, allowed.path().join("config.json")).unwrap();
        let mut ctx = ToolContext::with_all_capabilities();
        ctx.allowed_read_roots = vec![allowed.path().to_path_buf()];
        ctx.allowed_write_roots = vec![allowed.path().to_path_buf()];
        let result = ConfigGetTool
            .execute(
                serde_json::json!({"impulse_dir": allowed.path().display().to_string()}),
                &ctx,
            )
            .await;
        assert!(
            matches!(result, Err(ToolError::PathNotAllowed(_))),
            "a symlink out of the roots must be refused, got {result:?}"
        );
    }

    /// Recorded review P3: with no `impulse_dir`, the tool read a
    /// `.impulse` relative to the process's working directory instead of the
    /// session's own directory.
    #[tokio::test]
    async fn test_execute_defaults_to_the_contexts_impulse_dir() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.json"), r#"{"log_level": "trace"}"#).unwrap();
        let ctx = ToolContext {
            impulse_dir: dir.path().to_path_buf(),
            ..ToolContext::with_all_capabilities()
        };
        let result = ConfigGetTool
            .execute(serde_json::json!({"key": "log_level"}), &ctx)
            .await
            .unwrap();
        assert_eq!(
            result.output["exists"],
            serde_json::json!(true),
            "{}",
            result.output
        );
        assert!(
            result.output.to_string().contains("trace"),
            "{}",
            result.output
        );
    }

    #[test]
    fn test_descriptor() {
        let tool = ConfigGetTool;
        let desc = tool.descriptor();
        assert_eq!(desc.id, "config_get");
        assert_eq!(desc.category, ToolCategory::System);
    }

    #[tokio::test]
    async fn test_execute_no_config() {
        let tool = ConfigGetTool;
        let ctx = ToolContext::with_all_capabilities();
        let result = tool
            .execute(
                serde_json::json!({"impulse_dir": "/tmp/nonexistent_impulse_xyz"}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(result.output["exists"], false);
    }
}
