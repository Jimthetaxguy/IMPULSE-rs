use std::time::Instant;

use super::error::ToolError;
use super::traits::{Capability, DynamicTool, ParamType, ToolContext, ToolDescriptor, ToolResult};

pub struct ToolExecutor;

impl ToolExecutor {
    pub async fn execute(
        tool: &dyn DynamicTool,
        params: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        for cap in tool.required_capabilities() {
            if !ctx.has_capability(cap) {
                return Err(ToolError::MissingCapability(cap));
            }
        }

        tool.validate_params(&params)?;

        let descriptor = tool.descriptor();
        Self::validate_paths(&descriptor, &params, ctx, &tool.required_capabilities())?;

        let started = Instant::now();
        let future = tool.execute(params, ctx);
        let mut result = tokio::time::timeout(
            std::time::Duration::from_millis(ctx.timeout_ms.max(1)),
            future,
        )
        .await
        .map_err(|_| ToolError::Timeout(ctx.timeout_ms))??;

        result = Self::enforce_artifact_limit(result, ctx);
        result = Self::enforce_output_limit(result, ctx)?;
        result.metadata.insert(
            "duration_ms".into(),
            started.elapsed().as_millis().to_string(),
        );
        result.metadata.insert(
            "execution_origin".into(),
            ctx.execution_origin.as_str().to_string(),
        );

        Ok(result)
    }

    fn validate_paths(
        descriptor: &ToolDescriptor,
        params: &serde_json::Value,
        ctx: &ToolContext,
        capabilities: &[Capability],
    ) -> Result<(), ToolError> {
        let needs_read = capabilities.contains(&Capability::FileSystemRead);
        let needs_write = capabilities.contains(&Capability::FileSystemWrite);

        if !needs_read && !needs_write {
            return Ok(());
        }

        for param in &descriptor.params {
            if param.param_type != ParamType::FilePath {
                continue;
            }

            let Some(path_str) = params.get(&param.name).and_then(|v| v.as_str()) else {
                continue;
            };

            let resolved = ctx.resolve_path(path_str);
            // A tool that declares both capabilities may read and write any
            // path it is given, so the path has to pass both checks.
            let allowed = (!needs_read || ctx.is_path_allowed(&resolved, false))
                && (!needs_write || ctx.is_path_allowed(&resolved, true));

            if !allowed {
                return Err(ToolError::PathNotAllowed(resolved.display().to_string()));
            }
        }

        Ok(())
    }

    fn enforce_artifact_limit(mut result: ToolResult, ctx: &ToolContext) -> ToolResult {
        if result.artifacts.len() > ctx.max_artifacts {
            let dropped: Vec<String> = result.artifacts[ctx.max_artifacts..]
                .iter()
                .map(|path| path.display().to_string())
                .collect();
            result.artifacts.truncate(ctx.max_artifacts);
            let dropped_json = serde_json::Value::Array(
                dropped.into_iter().map(serde_json::Value::String).collect(),
            );
            result
                .metadata
                .insert("artifacts_truncated".into(), "true".to_string());
            result
                .metadata
                .insert("artifacts_dropped".into(), dropped_json.to_string());
        }
        result
    }

    fn enforce_output_limit(
        mut result: ToolResult,
        ctx: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let serialized = serde_json::to_vec(&result.output)?;
        if serialized.len() <= ctx.max_output_bytes {
            return Ok(result);
        }

        let preview = String::from_utf8_lossy(&serialized[..ctx.max_output_bytes]).to_string();
        let remainder_bytes = serialized.len() - ctx.max_output_bytes;
        let remainder = format!("not included; {remainder_bytes} bytes");
        let mut limited = serde_json::json!({
            "truncated": true,
            "preview": preview,
            "original_bytes": serialized.len(),
            "remainder": remainder.clone(),
        });
        if let Some(path) = result.artifacts.first() {
            limited["path"] = serde_json::Value::String(path.display().to_string());
        }
        result.output = limited;
        result
            .metadata
            .insert("output_truncated".into(), "true".to_string());
        result
            .metadata
            .insert("original_output_bytes".into(), serialized.len().to_string());
        result
            .metadata
            .insert("remainder".into(), remainder.clone());

        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;

    use super::*;
    use crate::tooling::{Capability, DynamicTool, ExecutionOrigin, ToolCategory, ToolParam};

    struct LargeOutputTool;

    #[async_trait]
    impl DynamicTool for LargeOutputTool {
        fn id(&self) -> &str {
            "large_output"
        }

        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                id: self.id().into(),
                name: "Large Output".into(),
                description: "Returns a large string".into(),
                version: "0.1.0".into(),
                category: ToolCategory::Utility,
                params: vec![],
            }
        }

        fn validate_params(&self, _params: &serde_json::Value) -> Result<(), ToolError> {
            Ok(())
        }

        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult::text("x".repeat(2048)))
        }

        fn required_capabilities(&self) -> Vec<Capability> {
            vec![]
        }
    }

    struct PathTool;

    struct SlowTool;

    struct ArtifactTool;

    #[async_trait]
    impl DynamicTool for PathTool {
        fn id(&self) -> &str {
            "path_tool"
        }

        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                id: self.id().into(),
                name: "Path Tool".into(),
                description: "Reads a path".into(),
                version: "0.1.0".into(),
                category: ToolCategory::Utility,
                params: vec![ToolParam {
                    name: "path".into(),
                    description: "Input path".into(),
                    param_type: ParamType::FilePath,
                    required: true,
                    default: None,
                }],
            }
        }

        fn validate_params(&self, _params: &serde_json::Value) -> Result<(), ToolError> {
            Ok(())
        }

        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult::text("ok"))
        }

        fn required_capabilities(&self) -> Vec<Capability> {
            vec![Capability::FileSystemRead]
        }
    }

    #[async_trait]
    impl DynamicTool for SlowTool {
        fn id(&self) -> &str {
            "slow_tool"
        }

        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                id: self.id().into(),
                name: "Slow Tool".into(),
                description: "Sleeps beyond the timeout".into(),
                version: "0.1.0".into(),
                category: ToolCategory::Utility,
                params: vec![],
            }
        }

        fn validate_params(&self, _params: &serde_json::Value) -> Result<(), ToolError> {
            Ok(())
        }

        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Ok(ToolResult::text("late"))
        }

        fn required_capabilities(&self) -> Vec<Capability> {
            vec![]
        }
    }

    #[async_trait]
    impl DynamicTool for ArtifactTool {
        fn id(&self) -> &str {
            "artifact_tool"
        }

        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                id: self.id().into(),
                name: "Artifact Tool".into(),
                description: "Returns many artifacts".into(),
                version: "0.1.0".into(),
                category: ToolCategory::Utility,
                params: vec![],
            }
        }

        fn validate_params(&self, _params: &serde_json::Value) -> Result<(), ToolError> {
            Ok(())
        }

        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult {
                output: serde_json::json!({"ok": true}),
                artifacts: vec![
                    std::path::PathBuf::from("one.txt"),
                    std::path::PathBuf::from("two.txt"),
                    std::path::PathBuf::from("three.txt"),
                ],
                metadata: std::collections::HashMap::new(),
            })
        }

        fn required_capabilities(&self) -> Vec<Capability> {
            vec![]
        }
    }

    #[tokio::test]
    async fn test_output_truncation() {
        let ctx = ToolContext {
            execution_origin: ExecutionOrigin::Test,
            max_output_bytes: 128,
            ..ToolContext::with_all_capabilities()
        };
        let result = ToolExecutor::execute(&LargeOutputTool, serde_json::json!({}), &ctx)
            .await
            .unwrap();
        assert_eq!(
            result.metadata.get("output_truncated").map(String::as_str),
            Some("true")
        );
    }

    #[tokio::test]
    async fn test_path_restriction() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = ToolContext {
            execution_origin: ExecutionOrigin::Test,
            allowed_read_roots: vec![tmp.path().to_path_buf()],
            ..ToolContext::default()
        };
        let err = ToolExecutor::execute(&PathTool, serde_json::json!({"path": "Cargo.toml"}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::PathNotAllowed(_)));
    }

    /// Declares both file capabilities, like the sweep and wipe tools.
    struct ReadWritePathTool;

    #[async_trait]
    impl DynamicTool for ReadWritePathTool {
        fn id(&self) -> &str {
            "read_write_path_tool"
        }

        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                params: vec![ToolParam {
                    name: "path".into(),
                    description: "Path read and then written".into(),
                    param_type: ParamType::FilePath,
                    required: true,
                    default: None,
                }],
                ..PathTool.descriptor()
            }
        }

        fn validate_params(&self, _params: &serde_json::Value) -> Result<(), ToolError> {
            Ok(())
        }

        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult::text("ok"))
        }

        fn required_capabilities(&self) -> Vec<Capability> {
            vec![Capability::FileSystemRead, Capability::FileSystemWrite]
        }
    }

    /// A tool that both reads and writes a path used to need only one of the
    /// two root lists to admit it, so a path in the read roots alone could
    /// reach a tool that writes it.
    #[tokio::test]
    async fn test_a_read_write_tool_needs_the_path_in_both_root_lists() {
        let read_only = tempfile::tempdir().unwrap();
        let write_only = tempfile::tempdir().unwrap();
        let both = tempfile::tempdir().unwrap();
        let ctx = ToolContext {
            execution_origin: ExecutionOrigin::Test,
            allowed_capabilities: [Capability::FileSystemRead, Capability::FileSystemWrite]
                .into_iter()
                .collect(),
            allowed_read_roots: vec![read_only.path().into(), both.path().into()],
            allowed_write_roots: vec![write_only.path().into(), both.path().into()],
            ..ToolContext::default()
        };
        for refused in [read_only.path(), write_only.path()] {
            let path = refused.join("f.txt");
            let err =
                ToolExecutor::execute(&ReadWritePathTool, serde_json::json!({"path": path}), &ctx)
                    .await
                    .unwrap_err();
            assert!(matches!(err, ToolError::PathNotAllowed(_)), "{err:?}");
        }
        let path = both.path().join("f.txt");
        ToolExecutor::execute(&ReadWritePathTool, serde_json::json!({"path": path}), &ctx)
            .await
            .expect("a path in both root lists is allowed");
    }

    /// An empty root list means unrestricted, so only the other list limits
    /// a read-write tool.
    #[tokio::test]
    async fn test_an_unrestricted_root_list_leaves_only_the_other_check() {
        let read_root = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let ctx = ToolContext {
            execution_origin: ExecutionOrigin::Test,
            allowed_capabilities: [Capability::FileSystemRead, Capability::FileSystemWrite]
                .into_iter()
                .collect(),
            allowed_read_roots: vec![read_root.path().into()],
            allowed_write_roots: vec![],
            ..ToolContext::default()
        };
        ToolExecutor::execute(
            &ReadWritePathTool,
            serde_json::json!({"path": read_root.path().join("f.txt")}),
            &ctx,
        )
        .await
        .expect("inside the read roots, with writes unrestricted");
        let err = ToolExecutor::execute(
            &ReadWritePathTool,
            serde_json::json!({"path": elsewhere.path().join("f.txt")}),
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ToolError::PathNotAllowed(_)), "{err:?}");
    }

    /// The write check doesn't refuse a raw `.impulse/config.json`; only the
    /// read check does, for MCP and voice. Requiring both keeps a read-write
    /// tool from reaching it through the write roots.
    #[tokio::test]
    async fn test_a_read_write_tool_cannot_reach_a_raw_config_for_a_remote_caller() {
        let root = tempfile::tempdir().unwrap();
        let impulse_dir = root.path().join(".impulse");
        std::fs::create_dir_all(&impulse_dir).unwrap();
        let ctx = ToolContext {
            execution_origin: ExecutionOrigin::Mcp,
            impulse_dir: impulse_dir.clone(),
            project_impulse_dir: impulse_dir.clone(),
            allowed_capabilities: [Capability::FileSystemRead, Capability::FileSystemWrite]
                .into_iter()
                .collect(),
            allowed_read_roots: vec![root.path().into()],
            allowed_write_roots: vec![impulse_dir.clone()],
            ..ToolContext::default()
        };
        let err = ToolExecutor::execute(
            &ReadWritePathTool,
            serde_json::json!({"path": impulse_dir.join("config.json")}),
            &ctx,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ToolError::PathNotAllowed(_)), "{err:?}");
    }

    #[tokio::test]
    async fn test_timeout_enforced() {
        let ctx = ToolContext {
            execution_origin: ExecutionOrigin::Test,
            timeout_ms: 10,
            ..ToolContext::with_all_capabilities()
        };
        let err = ToolExecutor::execute(&SlowTool, serde_json::json!({}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Timeout(10)));
    }

    #[tokio::test]
    async fn test_artifact_limit_enforced() {
        let ctx = ToolContext {
            execution_origin: ExecutionOrigin::Test,
            max_artifacts: 2,
            ..ToolContext::with_all_capabilities()
        };
        let result = ToolExecutor::execute(&ArtifactTool, serde_json::json!({}), &ctx)
            .await
            .unwrap();
        assert_eq!(result.artifacts.len(), 2);
        assert_eq!(
            result
                .metadata
                .get("artifacts_truncated")
                .map(String::as_str),
            Some("true")
        );
    }

    #[tokio::test]
    async fn test_artifact_limit_names_every_dropped_artifact() {
        let ctx = ToolContext {
            execution_origin: ExecutionOrigin::Test,
            max_artifacts: 1,
            ..ToolContext::with_all_capabilities()
        };
        let result = ToolExecutor::execute(&ArtifactTool, serde_json::json!({}), &ctx)
            .await
            .unwrap();
        assert_eq!(result.artifacts.len(), 1);
        assert_eq!(result.artifacts[0], std::path::PathBuf::from("one.txt"));
        let dropped: Vec<String> = serde_json::from_str(
            result
                .metadata
                .get("artifacts_dropped")
                .expect("dropped artifacts must be named"),
        )
        .expect("artifacts_dropped is a JSON list");
        assert_eq!(
            dropped,
            vec!["two.txt".to_string(), "three.txt".to_string()]
        );
        assert_eq!(
            result
                .metadata
                .get("artifacts_truncated")
                .map(String::as_str),
            Some("true")
        );
    }

    struct LargeFileTool;

    #[async_trait]
    impl DynamicTool for LargeFileTool {
        fn id(&self) -> &str {
            "large_file"
        }

        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                id: self.id().into(),
                name: "Large File".into(),
                description: "Returns a large string and a file path".into(),
                version: "0.1.0".into(),
                category: ToolCategory::Utility,
                params: vec![],
            }
        }

        fn validate_params(&self, _params: &serde_json::Value) -> Result<(), ToolError> {
            Ok(())
        }

        async fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult {
                output: serde_json::Value::String("x".repeat(2048)),
                artifacts: vec![std::path::PathBuf::from("out/result.txt")],
                metadata: std::collections::HashMap::new(),
            })
        }

        fn required_capabilities(&self) -> Vec<Capability> {
            vec![]
        }
    }

    #[tokio::test]
    async fn test_output_limit_states_remainder_bytes() {
        let ctx = ToolContext {
            execution_origin: ExecutionOrigin::Test,
            max_output_bytes: 128,
            ..ToolContext::with_all_capabilities()
        };
        let result = ToolExecutor::execute(&LargeFileTool, serde_json::json!({}), &ctx)
            .await
            .unwrap();
        let original = result.output["original_bytes"]
            .as_u64()
            .expect("original_bytes is recorded");
        let remainder = result.output["remainder"]
            .as_str()
            .expect("remainder names the bytes left out");
        let dropped = original - 128;
        assert_eq!(remainder, format!("not included; {dropped} bytes"));
        assert!(result.output["preview"].as_str().is_some());
        assert_eq!(result.output["path"], "out/result.txt");
        assert_eq!(
            result.metadata.get("remainder").map(String::as_str),
            Some(remainder)
        );
        assert_eq!(
            result.metadata.get("output_truncated").map(String::as_str),
            Some("true")
        );
    }
}
