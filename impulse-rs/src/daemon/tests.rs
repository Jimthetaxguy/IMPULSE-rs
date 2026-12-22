//! Daemon IPC Tests
//! Tests for socket communication, request/response handling

#[cfg(test)]
// clippy: tests module inside tests.rs is standard test organization
#[allow(clippy::module_inception)]
mod tests {
    use std::path::PathBuf;

    use crate::daemon::{DaemonRequest, DaemonResponse};
    use crate::state::{LiveState, Platform, Session, SessionStatus};

    // Re-import handler functions from the extracted handlers module.
    // super::super = daemon module (tests.rs is daemon::tests, inner mod is daemon::tests::tests)
    use super::super::actor_provenance::ConnectionClass;
    use super::super::handlers::{
        handle_delegation_request, handle_governed_task_request, handle_guard_request,
        handle_ops_request, handle_plugin_request, handle_session_request, handle_status,
        handle_steward_request, validate_request_fields,
    };

    /// Test DaemonRequest serialization/deserialization
    #[test]
    fn test_daemon_request_serialization() {
        // Test Ping
        let ping = DaemonRequest::Ping;
        let json = serde_json::to_string(&ping).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, DaemonRequest::Ping));

        // Test Status
        let status = DaemonRequest::Status;
        let json = serde_json::to_string(&status).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, DaemonRequest::Status));

        // Test CreateSession
        let create = DaemonRequest::CreateSession {
            name: "test-session".to_string(),
            platform: Some("claude-code".to_string()),
        };
        let json = serde_json::to_string(&create).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            parsed,
            DaemonRequest::CreateSession { name, platform: _ } if name == "test-session"
        ));

        // Test EndSession
        let end = DaemonRequest::EndSession {
            session_id: "test-123".to_string(),
            summary: "Test summary".to_string(),
        };
        let json = serde_json::to_string(&end).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            parsed,
            DaemonRequest::EndSession { session_id, summary: _ } if session_id == "test-123"
        ));

        // Test TrackFile
        let track_file = DaemonRequest::TrackFile {
            session_id: "test-123".to_string(),
            file_path: "/path/to/file.rs".to_string(),
        };
        let json = serde_json::to_string(&track_file).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            parsed,
            DaemonRequest::TrackFile { session_id: _, file_path } if file_path == "/path/to/file.rs"
        ));

        // Test TrackTool
        let track_tool = DaemonRequest::TrackTool {
            session_id: "test-123".to_string(),
            tool_name: "Write".to_string(),
        };
        let json = serde_json::to_string(&track_tool).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            parsed,
            DaemonRequest::TrackTool { session_id: _, tool_name } if tool_name == "Write"
        ));

        // Test GetSession
        let get = DaemonRequest::GetSession {
            session_id: "test-123".to_string(),
        };
        let json = serde_json::to_string(&get).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            parsed,
            DaemonRequest::GetSession { session_id } if session_id == "test-123"
        ));

        // Test ListSessions
        let list = DaemonRequest::ListSessions;
        let json = serde_json::to_string(&list).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, DaemonRequest::ListSessions));

        // Test Chat
        let chat = DaemonRequest::Chat {
            session_id: "test-123".to_string(),
            message: "Hello, world!".to_string(),
            inject_mode: Some("review".to_string()),
            inject_explain: true,
        };
        let json = serde_json::to_string(&chat).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            parsed,
            DaemonRequest::Chat {
                session_id,
                message,
                inject_mode,
                inject_explain
            } if session_id == "test-123"
                && message == "Hello, world!"
                && inject_mode.as_deref() == Some("review")
                && inject_explain
        ));

        // Test PublishTerminalOps
        let publish = DaemonRequest::PublishTerminalOps {
            report: impulse_ops::TerminalOpsReport {
                source_id: "gui-test".to_string(),
                published_at: impulse_ops::now_rfc3339(),
                agents: Vec::new(),
                context: impulse_ops::ContextHealthSummary::default(),
                interventions: Vec::new(),
            },
        };
        let json = serde_json::to_string(&publish).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            parsed,
            DaemonRequest::PublishTerminalOps { report } if report.source_id == "gui-test"
        ));

        let permissions = DaemonRequest::GetSupervisorPermissions;
        let json = serde_json::to_string(&permissions).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, DaemonRequest::GetSupervisorPermissions));

        let supervisor_chat = DaemonRequest::SupervisorChat {
            prompt: "Focus the stuck agent".to_string(),
            context: Some("One agent is blocked".to_string()),
        };
        let json = serde_json::to_string(&supervisor_chat).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            parsed,
            DaemonRequest::SupervisorChat { prompt, context }
                if prompt == "Focus the stuck agent"
                    && context.as_deref() == Some("One agent is blocked")
        ));

        let run_action = DaemonRequest::RunSupervisorAction {
            action: impulse_ops::SupervisorAction::SearchMemory {
                query: "compaction".to_string(),
            },
        };
        let json = serde_json::to_string(&run_action).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            parsed,
            DaemonRequest::RunSupervisorAction {
                action: impulse_ops::SupervisorAction::SearchMemory { query }
            } if query == "compaction"
        ));

        // Test DebugSnapshot
        let debug = DaemonRequest::DebugSnapshot;
        let json = serde_json::to_string(&debug).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, DaemonRequest::DebugSnapshot));
    }

    /// Test DaemonResponse serialization/deserialization
    #[test]
    fn test_daemon_response_serialization() {
        // Test Ok response
        let ok = DaemonResponse::Ok {
            result: serde_json::json!({"key": "value"}),
        };
        let json = serde_json::to_string(&ok).unwrap();
        let parsed: DaemonResponse = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, DaemonResponse::Ok { result } if result["key"] == "value"));

        // Test Error response
        let error = DaemonResponse::Error {
            message: "Something went wrong".to_string(),
            refusal: None,
        };
        let json = serde_json::to_string(&error).unwrap();
        let parsed: DaemonResponse = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            parsed,
            DaemonResponse::Error { message, .. } if message == "Something went wrong"
        ));
    }

    /// Test request/response round-trip
    #[test]
    fn test_request_response_roundtrip() {
        let requests = vec![
            DaemonRequest::Ping,
            DaemonRequest::Status,
            DaemonRequest::CreateSession {
                name: "roundtrip-test".to_string(),
                platform: Some("opencode".to_string()),
            },
            DaemonRequest::EndSession {
                session_id: "abc123".to_string(),
                summary: "Roundtrip test".to_string(),
            },
            DaemonRequest::TrackFile {
                session_id: "abc123".to_string(),
                file_path: "src/main.rs".to_string(),
            },
            DaemonRequest::TrackTool {
                session_id: "abc123".to_string(),
                tool_name: "Edit".to_string(),
            },
            DaemonRequest::GetSession {
                session_id: "abc123".to_string(),
            },
            DaemonRequest::ListSessions,
            DaemonRequest::Chat {
                session_id: "abc123".to_string(),
                message: "Test message".to_string(),
                inject_mode: None,
                inject_explain: false,
            },
            DaemonRequest::AgentAssist {
                prompt: "Review pane activity".to_string(),
                context: Some("Two panes active".to_string()),
                insights: Vec::new(),
            },
            DaemonRequest::PublishTerminalOps {
                report: impulse_ops::TerminalOpsReport {
                    source_id: "gui-test".to_string(),
                    published_at: impulse_ops::now_rfc3339(),
                    agents: Vec::new(),
                    context: impulse_ops::ContextHealthSummary::default(),
                    interventions: Vec::new(),
                },
            },
            DaemonRequest::GetSupervisorPermissions,
            DaemonRequest::SupervisorChat {
                prompt: "Show me pending reviews".to_string(),
                context: None,
            },
            DaemonRequest::RunSupervisorAction {
                action: impulse_ops::SupervisorAction::FocusAgent {
                    agent_id: "tab-1".to_string(),
                    session_id: None,
                },
            },
            DaemonRequest::GuardEvaluate {
                target: "bash".to_string(),
                action: "git push --force main".to_string(),
            },
            DaemonRequest::GuardList,
        ];

        for request in requests {
            let json = serde_json::to_string(&request).unwrap();
            let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
            assert_eq!(serde_json::to_string(&parsed).unwrap(), json);
        }
    }

    /// Test GuardEvaluate and GuardList request serde roundtrip
    #[test]
    fn test_guard_evaluate_request_serde() {
        // Test GuardEvaluate from JSON
        let json =
            r#"{"type":"GuardEvaluate","data":{"target":"bash","action":"git push --force main"}}"#;
        let request: DaemonRequest = serde_json::from_str(json).unwrap();
        assert!(matches!(request, DaemonRequest::GuardEvaluate { .. }));

        // Verify field values
        if let DaemonRequest::GuardEvaluate { target, action } = &request {
            assert_eq!(target, "bash");
            assert_eq!(action, "git push --force main");
        }

        // Test GuardList from JSON
        let json2 = r#"{"type":"GuardList"}"#;
        let request2: DaemonRequest = serde_json::from_str(json2).unwrap();
        assert!(matches!(request2, DaemonRequest::GuardList));

        // Test struct-to-JSON roundtrip for GuardEvaluate
        let guard_eval = DaemonRequest::GuardEvaluate {
            target: "file-write".to_string(),
            action: "write /etc/passwd".to_string(),
        };
        let serialized = serde_json::to_string(&guard_eval).unwrap();
        let value: serde_json::Value = serde_json::from_str(&serialized).unwrap();
        assert_eq!(value["type"], "GuardEvaluate");
        assert_eq!(value["data"]["target"], "file-write");
        assert_eq!(value["data"]["action"], "write /etc/passwd");

        // Test struct-to-JSON roundtrip for GuardList
        let guard_list = DaemonRequest::GuardList;
        let serialized2 = serde_json::to_string(&guard_list).unwrap();
        let value2: serde_json::Value = serde_json::from_str(&serialized2).unwrap();
        assert_eq!(value2["type"], "GuardList");
    }

    /// Test malformed request handling
    #[test]
    fn test_malformed_request() {
        let malformed_requests = vec![
            "{invalid json}",
            "{\"type\": \"Unknown\"}",
            "{\"type\": \"CreateSession\"}", // missing required fields
            "",
            "null",
        ];

        for malformed in malformed_requests {
            let result: Result<DaemonRequest, _> = serde_json::from_str(malformed);
            // These should all fail to parse
            assert!(
                result.is_err() || malformed.is_empty(),
                "Expected parse failure for: {}",
                malformed
            );
        }
    }

    /// Test socket path generation
    #[test]
    fn test_socket_path_format() {
        let socket_path = PathBuf::from("/tmp/test.sock");

        assert!(socket_path.to_string_lossy().ends_with(".sock"));
        assert_eq!(socket_path.file_name().unwrap(), "test.sock");
    }

    /// Test client request building
    #[test]
    fn test_client_request_building() {
        // Test building CreateSession request
        let create = DaemonRequest::CreateSession {
            name: "client-test".to_string(),
            platform: Some("claude-code".to_string()),
        };
        let json = serde_json::to_string(&create).unwrap();

        // Verify it's valid JSON with expected structure
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["type"], "CreateSession");
        assert_eq!(value["data"]["name"], "client-test");
        assert_eq!(value["data"]["platform"], "claude-code");

        // Test building Chat request
        let chat = DaemonRequest::Chat {
            session_id: "session-123".to_string(),
            message: "What files were modified?".to_string(),
            inject_mode: Some("apply".to_string()),
            inject_explain: true,
        };
        let json = serde_json::to_string(&chat).unwrap();

        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["type"], "Chat");
        assert_eq!(value["data"]["session_id"], "session-123");
        assert_eq!(value["data"]["message"], "What files were modified?");
        assert_eq!(value["data"]["inject_mode"], "apply");
        assert_eq!(value["data"]["inject_explain"], true);
    }

    /// Test response parsing
    #[test]
    fn test_response_parsing() {
        // Test parsing Ok response
        let ok_json = r#"{"type":"Ok","data":{"result":{"status":"ok"}}}"#;
        let parsed: DaemonResponse = serde_json::from_str(ok_json).unwrap();
        assert!(matches!(parsed, DaemonResponse::Ok { .. }));

        // Test parsing Error response
        let error_json = r#"{"type":"Error","data":{"message":"Session not found"}}"#;
        let parsed: DaemonResponse = serde_json::from_str(error_json).unwrap();
        assert!(matches!(
            parsed,
            DaemonResponse::Error { message, .. } if message == "Session not found"
        ));

        // Test parsing unknown response type
        let unknown_json = r#"{"type":"Unknown","data":{}}"#;
        let result: Result<DaemonResponse, _> = serde_json::from_str(unknown_json);
        assert!(result.is_err());
    }

    /// Test Session ID format
    #[test]
    fn test_session_id_format() {
        let session = Session::new(
            "format-test".to_string(),
            Some(crate::state::Platform::ClaudeCode),
        );

        // Session ID should follow format: {working-dir}-{timestamp}-{uuid8}
        let parts: Vec<&str> = session.id.split('-').collect();
        assert!(parts.len() >= 3, "Session ID should have at least 3 parts");

        // Last part should be 8 characters (uuid8)
        let last_part = parts.last().unwrap();
        assert_eq!(last_part.len(), 8, "UUID part should be 8 characters");
    }

    /// Test Session status transitions
    #[test]
    fn test_session_status_transitions() {
        let mut session = Session::new("status-test".to_string(), None);

        // Initial status should be Active
        assert_eq!(session.status, SessionStatus::Active);

        // Test all status transitions
        session.set_status(SessionStatus::Idle);
        assert_eq!(session.status, SessionStatus::Idle);

        session.set_status(SessionStatus::Waiting);
        assert_eq!(session.status, SessionStatus::Waiting);

        session.set_status(SessionStatus::Completed);
        assert_eq!(session.status, SessionStatus::Completed);

        session.set_status(SessionStatus::Error);
        assert_eq!(session.status, SessionStatus::Error);

        // Can transition back to Active
        session.set_status(SessionStatus::Active);
        assert_eq!(session.status, SessionStatus::Active);
    }

    /// Test file tracking
    #[test]
    fn test_file_tracking() {
        let mut session = Session::new("file-test".to_string(), None);

        // Add first file
        session.add_file("src/main.rs");
        assert_eq!(session.active_files.len(), 1);
        assert!(session.active_files.contains(&"src/main.rs".to_string()));

        // Add duplicate - should not create duplicate
        session.add_file("src/main.rs");
        assert_eq!(session.active_files.len(), 1);

        // Add another file
        session.add_file("src/lib.rs");
        assert_eq!(session.active_files.len(), 2);

        // Verify order (most recent last)
        assert_eq!(session.active_files[0], "src/main.rs");
    }

    /// Test tool tracking with bounded history
    #[test]
    fn test_tool_tracking_bounded() {
        let mut session = Session::new("tool-test".to_string(), None);

        // Add more than 20 tools
        for i in 0..25 {
            session.add_tool(&format!("Tool{}", i));
        }

        // Should be bounded to 20
        assert_eq!(session.recent_tools.len(), 20);

        // Most recent should be first
        assert_eq!(session.recent_tools[0], "Tool24");

        // Adding same tool should move it to front
        session.add_tool("Tool0");
        assert_eq!(session.recent_tools[0], "Tool0");
        assert_eq!(session.recent_tools.len(), 20);
    }

    /// Test LiveState operations
    #[test]
    fn test_live_state_operations() {
        let mut state = LiveState::new();

        // Initially empty
        assert!(state.sessions.is_empty());

        // Add session
        let session = Session::new("state-test".to_string(), None);
        let id = session.id.clone();
        state.add_session(session);

        assert_eq!(state.sessions.len(), 1);
        assert!(state.get_session(&id).is_some());

        // Remove session
        let removed = state.remove_session(&id);
        assert!(removed.is_some());
        assert!(state.sessions.is_empty());

        // List sessions should be empty
        let sessions = state.list_sessions();
        assert!(sessions.is_empty());
    }

    /// Test session context building for chat
    #[test]
    fn test_session_context_building() {
        let mut session = Session::new("context-test".to_string(), Some(Platform::ClaudeCode));

        // Add files
        session.add_file("src/main.rs");
        session.add_file("src/lib.rs");

        // Add tools
        session.add_tool("Write");
        session.add_tool("Read");
        session.add_tool("Edit");

        // Build context prompt
        let files_list = session.active_files.join(", ");
        let tools_list = session.recent_tools.join(", ");

        let context_prompt = format!(
            "Session Context:\n- Session: {} (ID: {})\n- Files touched: {}\n- Recent tools: {}\n\nUser question: What files did I modify?",
            session.name, session.id, files_list, tools_list
        );

        assert!(context_prompt.contains("src/main.rs"));
        assert!(context_prompt.contains("src/lib.rs"));
        assert!(context_prompt.contains("Write"));
        assert!(context_prompt.contains("Edit"));
        assert!(context_prompt.contains("User question:"));
    }

    /// Test AgentAssist request serialization/deserialization
    #[test]
    fn test_agent_assist_request_serialization() {
        // Test with both prompt and context
        let request = DaemonRequest::AgentAssist {
            prompt: "Review the changes in pane 1".to_string(),
            context: Some("Pane 1 modified src/main.rs and src/lib.rs".to_string()),
            insights: Vec::new(),
        };
        let json = serde_json::to_string(&request).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            parsed,
            DaemonRequest::AgentAssist { prompt, context, .. }
                if prompt == "Review the changes in pane 1"
                && context.as_deref() == Some("Pane 1 modified src/main.rs and src/lib.rs")
        ));

        // Verify JSON structure
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["type"], "AgentAssist");
        assert_eq!(value["data"]["prompt"], "Review the changes in pane 1");
        assert_eq!(
            value["data"]["context"],
            "Pane 1 modified src/main.rs and src/lib.rs"
        );

        // Test with prompt only (no context)
        let request_no_ctx = DaemonRequest::AgentAssist {
            prompt: "Summarize current progress".to_string(),
            context: None,
            insights: Vec::new(),
        };
        let json2 = serde_json::to_string(&request_no_ctx).unwrap();
        let parsed2: DaemonRequest = serde_json::from_str(&json2).unwrap();
        assert!(matches!(
            parsed2,
            DaemonRequest::AgentAssist { prompt, context, .. }
                if prompt == "Summarize current progress"
                && context.is_none()
        ));

        // Test backward compatibility: JSON without insights field should deserialize
        let legacy_json = r#"{"type":"AgentAssist","data":{"prompt":"test","context":null}}"#;
        let parsed_legacy: DaemonRequest = serde_json::from_str(legacy_json).unwrap();
        assert!(matches!(
            parsed_legacy,
            DaemonRequest::AgentAssist { insights, .. } if insights.is_empty()
        ));
    }

    /// Test AgentAssistResult response serialization/deserialization
    #[test]
    fn test_agent_assist_result_serialization() {
        // Test success response
        let success = DaemonResponse::AgentAssistResult {
            success: true,
            response: "No conflicts detected between panes".to_string(),
            recommendations: Vec::new(),
            pane_summaries: Vec::new(),
        };
        let json = serde_json::to_string(&success).unwrap();
        let parsed: DaemonResponse = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            parsed,
            DaemonResponse::AgentAssistResult { success, response, .. }
                if success && response == "No conflicts detected between panes"
        ));

        // Verify JSON structure
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["type"], "AgentAssistResult");
        assert_eq!(value["data"]["success"], true);
        assert_eq!(
            value["data"]["response"],
            "No conflicts detected between panes"
        );

        // Test failure response
        let failure = DaemonResponse::AgentAssistResult {
            success: false,
            response: "Impulse Agent not configured".to_string(),
            recommendations: Vec::new(),
            pane_summaries: Vec::new(),
        };
        let json2 = serde_json::to_string(&failure).unwrap();
        let parsed2: DaemonResponse = serde_json::from_str(&json2).unwrap();
        assert!(matches!(
            parsed2,
            DaemonResponse::AgentAssistResult { success, response, .. }
                if !success && response == "Impulse Agent not configured"
        ));
    }

    /// Test AgentAssist round-trip through serialization
    #[test]
    fn test_agent_assist_roundtrip() {
        let requests = vec![
            DaemonRequest::AgentAssist {
                prompt: "Check for file conflicts".to_string(),
                context: Some("pane-1: src/main.rs, pane-2: src/main.rs".to_string()),
                insights: Vec::new(),
            },
            DaemonRequest::AgentAssist {
                prompt: "What should I work on next?".to_string(),
                context: None,
                insights: Vec::new(),
            },
        ];

        for request in requests {
            let json = serde_json::to_string(&request).unwrap();
            let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
            assert_eq!(serde_json::to_string(&parsed).unwrap(), json);
        }

        let responses = vec![
            DaemonResponse::AgentAssistResult {
                success: true,
                response: "All clear".to_string(),
                recommendations: Vec::new(),
                pane_summaries: Vec::new(),
            },
            DaemonResponse::AgentAssistResult {
                success: false,
                response: "Agent not ready".to_string(),
                recommendations: Vec::new(),
                pane_summaries: Vec::new(),
            },
        ];

        for response in responses {
            let json = serde_json::to_string(&response).unwrap();
            let parsed: DaemonResponse = serde_json::from_str(&json).unwrap();
            assert_eq!(serde_json::to_string(&parsed).unwrap(), json);
        }
    }

    /// Test session context with no files/tools
    #[test]
    fn test_session_context_empty() {
        let session = Session::new("empty-session".to_string(), None);

        let files_list = session.active_files.join(", ");
        let tools_list = session.recent_tools.join(", ");

        assert!(files_list.is_empty());
        assert!(tools_list.is_empty());

        let context_prompt = format!(
            "Files: {}, Tools: {}",
            if files_list.is_empty() {
                "none".to_string()
            } else {
                files_list
            },
            if tools_list.is_empty() {
                "none".to_string()
            } else {
                tools_list
            }
        );

        assert!(context_prompt.contains("none"));
    }

    // ── Plugin IPC serde ────────────────────────────────────────────────

    #[test]
    fn test_list_plugins_request_serde() {
        let req = DaemonRequest::ListPlugins;
        let json = serde_json::to_string(&req).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, DaemonRequest::ListPlugins));
    }

    #[test]
    fn test_invoke_plugin_request_serde() {
        let req = DaemonRequest::InvokePlugin {
            name: "office".to_string(),
            input: crate::plugin::PluginInput::new()
                .with_path(PathBuf::from("/test/file.docx"))
                .with_query("extract"),
        };
        let json = serde_json::to_string(&req).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, DaemonRequest::InvokePlugin { ref name, .. } if name == "office"));
    }

    #[test]
    fn test_invoke_plugin_default_input() {
        // InvokePlugin with only a name should deserialize with default PluginInput
        let json = r#"{"type":"InvokePlugin","data":{"name":"test-plugin"}}"#;
        let parsed: DaemonRequest = serde_json::from_str(json).unwrap();
        match parsed {
            DaemonRequest::InvokePlugin { name, input } => {
                assert_eq!(name, "test-plugin");
                assert!(input.path.is_none());
                assert!(input.query.is_none());
            }
            _ => panic!("Expected InvokePlugin"),
        }
    }

    #[test]
    fn test_list_plugins_json_roundtrip() {
        let json = r#"{"type":"ListPlugins"}"#;
        let parsed: DaemonRequest = serde_json::from_str(json).unwrap();
        assert!(matches!(parsed, DaemonRequest::ListPlugins));
        let re_serialized = serde_json::to_string(&parsed).unwrap();
        let reparsed: DaemonRequest = serde_json::from_str(&re_serialized).unwrap();
        assert!(matches!(reparsed, DaemonRequest::ListPlugins));
    }

    // -- Plugin registry initialization test --------------------------------------

    // `init_global_registry` registers the office context provider only when the
    // `office-support` feature is compiled in (`src/plugin/registry.rs`). Without
    // it, nothing registers a context provider or an action handler, so the two
    // variants below assert what each configuration actually produces instead of
    // one assertion that is only true under the default feature set.

    #[cfg(feature = "office-support")]
    #[test]
    fn test_init_global_registry_with_office_support_registers_office_provider() {
        let registry = crate::plugin::registry::init_global_registry();
        let providers = registry.list_context_providers().unwrap();
        assert!(
            providers.iter().any(|p| p.name == "office"),
            "init_global_registry should register the office context provider, got {:?}",
            providers
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>()
        );
        for format in [
            crate::office::OfficeFormat::Docx,
            crate::office::OfficeFormat::Xlsx,
            crate::office::OfficeFormat::Csv,
        ] {
            assert!(
                registry.supports_format(format).unwrap(),
                "office provider should be registered for {}",
                format.as_str()
            );
        }
        // Legacy `.xls` cannot be read under the office bounds, so the
        // provider does not claim it.
        assert!(!registry
            .supports_format(crate::office::OfficeFormat::Xls)
            .unwrap());
    }

    #[cfg(not(feature = "office-support"))]
    #[test]
    fn test_init_global_registry_without_office_support_registers_no_plugins() {
        let registry = crate::plugin::registry::init_global_registry();
        let providers = registry.list_context_providers().unwrap();
        assert!(
            providers.is_empty(),
            "no context provider is registered without office-support, got {:?}",
            providers
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>()
        );
        assert!(
            registry.list_action_handlers().unwrap().is_empty(),
            "no action handler is registered by init_global_registry"
        );
    }

    #[test]
    fn test_init_global_registry_is_idempotent_and_returns_global() {
        let first = crate::plugin::registry::init_global_registry();
        let providers_before = first
            .list_context_providers()
            .unwrap()
            .into_iter()
            .map(|provider| provider.name)
            .collect::<std::collections::BTreeSet<_>>();
        let second = crate::plugin::registry::init_global_registry();
        let providers_after = second
            .list_context_providers()
            .unwrap()
            .into_iter()
            .map(|provider| provider.name)
            .collect::<std::collections::BTreeSet<_>>();
        assert!(
            std::ptr::eq(first, second),
            "init_global_registry must return the single global registry"
        );
        assert!(
            std::ptr::eq(first, crate::plugin::registry::global_registry()),
            "init_global_registry must return the same instance as global_registry"
        );
        assert_eq!(
            providers_before, providers_after,
            "re-initializing must not change the provider set"
        );
    }

    // -- Protocol versioning tests -----------------------------------------------

    #[test]
    fn test_protocol_version_constant_defined() {
        const { assert!(crate::daemon::PROTOCOL_VERSION >= 1) };
    }

    #[test]
    fn test_ping_response_includes_protocol_version() {
        let ping_response =
            serde_json::json!({"pong": true, "protocol_version": crate::daemon::PROTOCOL_VERSION});
        assert_eq!(
            ping_response["protocol_version"].as_u64().unwrap(),
            crate::daemon::PROTOCOL_VERSION as u64
        );
    }

    #[test]
    fn test_status_response_includes_protocol_version() {
        let status_response = serde_json::json!({
            "sessions": 2,
            "active": 1,
            "protocol_version": crate::daemon::PROTOCOL_VERSION,
        });
        assert_eq!(
            status_response["protocol_version"].as_u64().unwrap(),
            crate::daemon::PROTOCOL_VERSION as u64
        );
    }

    // -- Handler integration tests -----------------------------------------------

    fn test_state() -> (tempfile::TempDir, std::sync::Arc<crate::state::State>) {
        let tmp = tempfile::TempDir::new().unwrap();
        let st = crate::state::State::new(tmp.path().to_path_buf()).unwrap();
        (tmp, std::sync::Arc::new(st))
    }

    #[tokio::test]
    async fn test_handle_status_empty() {
        let (_tmp, state) = test_state();
        let resp = handle_status(&state).await;
        match resp {
            DaemonResponse::Ok { result } => {
                assert_eq!(result["sessions"].as_u64().unwrap(), 0);
                assert_eq!(result["active"].as_u64().unwrap(), 0);
                assert!(result["protocol_version"].as_u64().is_some());
                // No `.impulse/project.json` yet: the block is present and null.
                assert!(result["project"].is_null(), "{result}");
            }
            _ => panic!("Expected Ok response"),
        }
    }

    /// ADR-0025 rule 1: `Status` reports the minted id, its label, the
    /// folder-name id, and whether the root moved since the id was minted.
    #[tokio::test]
    async fn test_handle_status_reports_the_project_identity() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("status-repo");
        let impulse_dir = root.join(".impulse");
        std::fs::create_dir_all(&impulse_dir).unwrap();
        let state = std::sync::Arc::new(crate::state::State::new(impulse_dir.clone()).unwrap());
        let identity = state.ensure_project_identity().unwrap();

        let DaemonResponse::Ok { result } = handle_status(&state).await else {
            panic!("Expected Ok response");
        };
        let project = &result["project"];
        assert_eq!(project["id"], identity.project_id().as_str());
        assert_eq!(project["label"], "status-repo");
        assert_eq!(project["storage_id"], "status-repo");
        assert_eq!(project["origin_legacy_id"], "status-repo");
        assert_eq!(project["root_moved"], false);
        assert!(project.get("error").is_none(), "{project}");

        // The same `.impulse` under another root (a copy): same id, moved.
        let copy_root = tmp.path().join("status-copy");
        let copy_dir = copy_root.join(".impulse");
        std::fs::create_dir_all(&copy_dir).unwrap();
        std::fs::copy(
            crate::state::project_identity::identity_path(&impulse_dir),
            crate::state::project_identity::identity_path(&copy_dir),
        )
        .unwrap();
        let copy = std::sync::Arc::new(crate::state::State::new(copy_dir).unwrap());
        let DaemonResponse::Ok { result } = handle_status(&copy).await else {
            panic!("Expected Ok response");
        };
        assert_eq!(result["project"]["id"], identity.project_id().as_str());
        assert_eq!(result["project"]["root_moved"], true);
    }

    /// After a folder rename, records are stored under the *current* folder
    /// name, so `storage_id` reports that, while `origin_legacy_id` keeps the
    /// name recorded when the id was minted.
    #[tokio::test]
    async fn test_handle_status_after_a_rename_reports_the_live_storage_id() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("before-rename");
        std::fs::create_dir_all(root.join(".impulse")).unwrap();
        let identity = {
            let state = crate::state::State::new(root.join(".impulse")).unwrap();
            state.ensure_project_identity().unwrap()
        };
        let renamed = tmp.path().join("after-rename");
        std::fs::rename(&root, &renamed).unwrap();

        let state =
            std::sync::Arc::new(crate::state::State::new(renamed.join(".impulse")).unwrap());
        assert_eq!(state.governed_project_id(), "after-rename");
        let DaemonResponse::Ok { result } = handle_status(&state).await else {
            panic!("Expected Ok response");
        };
        let project = &result["project"];
        assert_eq!(project["id"], identity.project_id().as_str());
        assert_eq!(project["label"], "before-rename");
        assert_eq!(project["storage_id"], "after-rename");
        assert_eq!(project["storage_id"], state.governed_project_id());
        assert_eq!(project["origin_legacy_id"], "before-rename");
        assert_eq!(project["root_moved"], true);
    }

    /// A corrupt `project.json` is reported as an `error`, unlike a missing
    /// one (`null`).
    #[tokio::test]
    async fn test_handle_status_reports_a_corrupt_project_identity() {
        let tmp = tempfile::TempDir::new().unwrap();
        let impulse_dir = tmp.path().join("corrupt-repo").join(".impulse");
        std::fs::create_dir_all(&impulse_dir).unwrap();
        std::fs::write(
            crate::state::project_identity::identity_path(&impulse_dir),
            b"not json",
        )
        .unwrap();
        let state = std::sync::Arc::new(crate::state::State::new(impulse_dir).unwrap());
        let DaemonResponse::Ok { result } = handle_status(&state).await else {
            panic!("Expected Ok response");
        };
        let project = &result["project"];
        let error = project["error"].as_str().expect("an error string");
        assert!(error.contains("project.json"), "{error}");
        assert!(project.get("id").is_none(), "{project}");
    }

    #[tokio::test]
    async fn test_publish_then_subscribe_reconciles_terminal_agent_through_real_handler() {
        let (_tmp, state) = test_state();
        let telemetry = std::sync::Arc::new(tokio::sync::RwLock::new(
            crate::ops_workbench::TerminalOpsTelemetryStore::default(),
        ));
        let report = impulse_ops::TerminalOpsReport {
            source_id: "desktop-handler-proof".to_string(),
            published_at: impulse_ops::now_rfc3339(),
            agents: vec![impulse_ops::AgentRuntime {
                id: "codex-live".to_string(),
                label: "Codex".to_string(),
                backend_kind: "codex".to_string(),
                working_directory: "/tmp/project".to_string(),
                status: "working: verify daemon truth".to_string(),
                current_task: Some("verify daemon truth".to_string()),
                active: true,
                agent_status: impulse_ops::AgentStatus::Working {
                    task: "verify daemon truth".to_string(),
                },
                ..Default::default()
            }],
            context: impulse_ops::ContextHealthSummary::default(),
            interventions: Vec::new(),
        };

        let published = handle_ops_request(
            DaemonRequest::PublishTerminalOps { report },
            &state,
            &telemetry,
        )
        .await;
        assert!(matches!(
            published,
            DaemonResponse::Ok { result } if result["accepted"] == true
        ));

        let subscribed = handle_ops_request(
            DaemonRequest::SubscribeOps { since_seq: None },
            &state,
            &telemetry,
        )
        .await;
        let DaemonResponse::Ok { result } = subscribed else {
            panic!("expected subscribed ops snapshot");
        };
        let subscription: impulse_ops::OpsSubscription =
            serde_json::from_value(result).expect("typed subscription");
        let agent = subscription
            .snapshot
            .agents
            .iter()
            .find(|agent| agent.id == "codex-live")
            .expect("published terminal agent");
        assert!(agent.ephemeral);
        assert!(agent.active);
        assert_eq!(agent.current_task.as_deref(), Some("verify daemon truth"));
        assert_eq!(
            agent.agent_status,
            impulse_ops::AgentStatus::Working {
                task: "verify daemon truth".to_string(),
            }
        );
    }

    #[tokio::test]
    async fn governed_task_wire_handler_registers_mutates_gets_and_lists_authoritative_state() {
        use impulse_ops::governed_task::{
            GovernedActor, GovernedActorKind, GovernedExecutionState, GovernedRequestId,
            GovernedTaskMutation, GovernedTaskMutationRequest, GovernedTaskRegistration,
            GovernedTaskRun,
        };

        let tmp = tempfile::TempDir::new().unwrap();
        let project_root = tmp.path().join("daemon-project");
        let impulse_dir = project_root.join(".impulse");
        std::fs::create_dir_all(&impulse_dir).unwrap();
        let state = std::sync::Arc::new(crate::state::State::new(impulse_dir).unwrap());
        let registration = GovernedTaskRegistration::builder(
            "daemon-register-1",
            "daemon-task-1",
            "daemon-project",
            project_root.display().to_string(),
            "exercise the real governed task route",
            "worker-1",
            "codex",
        )
        .build()
        .unwrap();
        let wire = serde_json::to_string(&DaemonRequest::RegisterGovernedTask { registration })
            .expect("serialize register request");
        let request: DaemonRequest =
            serde_json::from_str(&wire).expect("deserialize register request");

        let registered =
            handle_governed_task_request(request, &state, ConnectionClass::Operator).await;
        let DaemonResponse::Ok { result } = registered else {
            panic!("expected governed task registration success");
        };
        let task: GovernedTaskRun = serde_json::from_value(result).unwrap();
        assert_eq!(task.revision, 0);

        let running = handle_governed_task_request(
            DaemonRequest::MutateGovernedTask {
                request: GovernedTaskMutationRequest {
                    request_id: GovernedRequestId::try_new("daemon-running-1").unwrap(),
                    project_id: task.project_id.clone(),
                    task_id: task.id.clone(),
                    expected_revision: task.revision,
                    mutation: GovernedTaskMutation::MarkRunning {
                        actor: GovernedActor {
                            kind: GovernedActorKind::System,
                            id: "daemon-handler-test".to_string(),
                        },
                    },
                    fencing_generation: None,
                },
            },
            &state,
            ConnectionClass::Operator,
        )
        .await;
        let DaemonResponse::Ok { result } = running else {
            panic!("expected governed task mutation success");
        };
        let running: GovernedTaskRun = serde_json::from_value(result).unwrap();
        assert_eq!(running.revision, 1);
        assert_eq!(running.execution_state, GovernedExecutionState::Running);

        let fetched = handle_governed_task_request(
            DaemonRequest::GetGovernedTask {
                project_id: running.project_id.clone(),
                task_id: running.id.clone(),
            },
            &state,
            ConnectionClass::Operator,
        )
        .await;
        let DaemonResponse::Ok { result } = fetched else {
            panic!("expected governed task get success");
        };
        assert_eq!(
            serde_json::from_value::<Option<GovernedTaskRun>>(result)
                .unwrap()
                .unwrap(),
            running
        );

        let listed = handle_governed_task_request(
            DaemonRequest::ListGovernedTasks {
                project_id: "daemon-project".to_string(),
            },
            &state,
            ConnectionClass::Operator,
        )
        .await;
        let DaemonResponse::Ok { result } = listed else {
            panic!("expected governed task list success");
        };
        let tasks: Vec<GovernedTaskRun> = serde_json::from_value(result).unwrap();
        assert_eq!(tasks, vec![running]);
    }

    #[tokio::test]
    async fn governed_task_page_walks_the_same_tasks_as_the_full_list_for_any_connection() {
        use impulse_ops::governed_task::{GovernedTaskRegistration, GovernedTaskRun};
        use impulse_ops::task_listing::{GovernedTaskPage, ListGovernedTasksPageRequest};

        let tmp = tempfile::TempDir::new().unwrap();
        let project_root = tmp.path().join("page-project");
        let impulse_dir = project_root.join(".impulse");
        std::fs::create_dir_all(&impulse_dir).unwrap();
        let state = std::sync::Arc::new(crate::state::State::new(impulse_dir).unwrap());
        for index in 0..5 {
            let registration = GovernedTaskRegistration::builder(
                format!("page-register-{index}"),
                format!("page-task-{index}"),
                "page-project",
                project_root.display().to_string(),
                "exercise the paged listing",
                "worker-1",
                "codex",
            )
            .build()
            .unwrap();
            let registered = handle_governed_task_request(
                DaemonRequest::RegisterGovernedTask { registration },
                &state,
                ConnectionClass::Operator,
            )
            .await;
            assert!(matches!(registered, DaemonResponse::Ok { .. }));
        }

        let DaemonResponse::Ok { result } = handle_governed_task_request(
            DaemonRequest::ListGovernedTasks {
                project_id: "page-project".to_string(),
            },
            &state,
            ConnectionClass::NonOperator,
        )
        .await
        else {
            panic!("expected full list success");
        };
        let full: Vec<GovernedTaskRun> = serde_json::from_value(result).unwrap();
        assert_eq!(full.len(), 5);

        let page_request =
            |cursor: Option<String>, limit: Option<u32>| DaemonRequest::ListGovernedTasksPage {
                request: ListGovernedTasksPageRequest {
                    project_id: "page-project".to_string(),
                    cursor,
                    limit,
                },
            };

        // A read: no operator capability needed. Pages of two walk all five.
        let mut paged = Vec::new();
        let mut cursor = None;
        let mut pages = 0;
        loop {
            let request = page_request(cursor.take(), Some(2));
            assert!(validate_request_fields(&request).is_ok());
            let DaemonResponse::Ok { result } =
                handle_governed_task_request(request, &state, ConnectionClass::NonOperator).await
            else {
                panic!("expected page success");
            };
            let page: GovernedTaskPage = serde_json::from_value(result).unwrap();
            assert_eq!(page.project_id, "page-project");
            assert!(page.tasks.len() <= 2);
            pages += 1;
            paged.extend(page.tasks);
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        assert_eq!(pages, 3);
        let ids = |tasks: &[GovernedTaskRun]| {
            tasks
                .iter()
                .map(|task| task.id.as_str().to_string())
                .collect::<Vec<_>>()
        };
        // Same tasks in the same order as the unpaged list, as returned.
        assert_eq!(ids(&paged), ids(&full));

        for (request, needle) in [
            (
                page_request(None, Some(0)),
                "limit must be between 1 and 200",
            ),
            (
                page_request(None, Some(201)),
                "limit must be between 1 and 200",
            ),
            (
                page_request(Some("page-task-1".into()), None),
                "cursor is not one this daemon issued",
            ),
            (
                DaemonRequest::ListGovernedTasksPage {
                    request: ListGovernedTasksPageRequest {
                        project_id: "another-project".to_string(),
                        cursor: None,
                        limit: None,
                    },
                },
                "another-project",
            ),
        ] {
            let DaemonResponse::Error { message, .. } =
                handle_governed_task_request(request, &state, ConnectionClass::NonOperator).await
            else {
                panic!("expected a refusal containing {needle:?}");
            };
            assert!(message.contains(needle), "{message}");
        }

        assert!(
            validate_request_fields(&DaemonRequest::ListGovernedTasksPage {
                request: ListGovernedTasksPageRequest {
                    project_id: "page\u{1b}project".to_string(),
                    cursor: None,
                    limit: None,
                },
            })
            .is_err()
        );
    }

    #[tokio::test]
    async fn test_handle_status_with_sessions() {
        let (_tmp, state) = test_state();
        state.create_session("s1".to_string(), None).await.unwrap();
        state.create_session("s2".to_string(), None).await.unwrap();
        let resp = handle_status(&state).await;
        match resp {
            DaemonResponse::Ok { result } => {
                assert_eq!(result["sessions"].as_u64().unwrap(), 2);
                assert_eq!(result["active"].as_u64().unwrap(), 2);
            }
            _ => panic!("Expected Ok response"),
        }
    }

    #[tokio::test]
    async fn test_handle_session_create() {
        let (_tmp, state) = test_state();
        let req = DaemonRequest::CreateSession {
            name: "test-session".to_string(),
            platform: Some("claude-code".to_string()),
        };
        let resp = handle_session_request(req, &state).await;
        match resp {
            DaemonResponse::Ok { result } => {
                assert!(!result["session_id"].as_str().unwrap().is_empty());
                assert_eq!(result["name"].as_str().unwrap(), "test-session");
            }
            _ => panic!("Expected Ok response"),
        }
    }

    fn delegation_tracker_handle(
    ) -> std::sync::Arc<tokio::sync::RwLock<crate::delegation::DelegationTracker>> {
        std::sync::Arc::new(tokio::sync::RwLock::new(
            crate::delegation::DelegationTracker::new(),
        ))
    }

    #[tokio::test]
    async fn test_handle_delegation_register_list_complete() {
        let tracker = delegation_tracker_handle();
        let spec = crate::delegation::types::DelegationSpec {
            task: "refactor auth".to_string(),
            target_files: vec!["src/auth.rs".to_string()],
            constraints: None,
            max_depth: 2,
            restricted_tools: vec![],
        };

        // Register → returns a delegation id.
        let resp = handle_delegation_request(
            DaemonRequest::RegisterDelegation {
                spec,
                coordinator_pane_id: 0,
                context_snapshot: "ctx".to_string(),
            },
            &tracker,
        )
        .await;
        let id = match resp {
            DaemonResponse::Ok { result } => result["delegation_id"].as_str().unwrap().to_string(),
            other => panic!("expected Ok, got {other:?}"),
        };
        assert!(!id.is_empty());

        // List → contains the registered delegation in the pending state.
        let resp = handle_delegation_request(DaemonRequest::ListDelegations, &tracker).await;
        match resp {
            DaemonResponse::Ok { result } => {
                let arr = result.as_array().expect("summaries array");
                assert_eq!(arr.len(), 1);
                assert_eq!(arr[0]["id"].as_str().unwrap(), id);
                assert_eq!(arr[0]["state"].as_str().unwrap(), "pending");
            }
            other => panic!("expected Ok, got {other:?}"),
        }

        // Complete → marks completed and returns a handoff prompt.
        let resp = handle_delegation_request(
            DaemonRequest::CompleteDelegation {
                delegation_id: id.clone(),
                summary: "done refactoring".to_string(),
                tool_trace: vec![],
                diff_summary: None,
            },
            &tracker,
        )
        .await;
        match resp {
            DaemonResponse::Ok { result } => {
                assert!(result["completed"].as_bool().unwrap());
                assert!(result["handoff_prompt"]
                    .as_str()
                    .unwrap()
                    .contains("Delegation Complete"));
            }
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    /// Review finding: the daemon accepted a second CompleteDelegation for
    /// the same id and replaced the first worker's result.
    #[tokio::test]
    async fn test_handle_delegation_second_completion_is_refused() {
        let tracker = delegation_tracker_handle();
        let spec = crate::delegation::types::DelegationSpec {
            task: "refactor auth".to_string(),
            target_files: vec![],
            constraints: None,
            max_depth: 2,
            restricted_tools: vec![],
        };
        let id = match handle_delegation_request(
            DaemonRequest::RegisterDelegation {
                spec,
                coordinator_pane_id: 0,
                context_snapshot: String::new(),
            },
            &tracker,
        )
        .await
        {
            DaemonResponse::Ok { result } => result["delegation_id"].as_str().unwrap().to_string(),
            other => panic!("expected Ok, got {other:?}"),
        };
        let complete = |summary: &str| DaemonRequest::CompleteDelegation {
            delegation_id: id.clone(),
            summary: summary.to_string(),
            tool_trace: vec![],
            diff_summary: None,
        };

        let first = handle_delegation_request(complete("worker A"), &tracker).await;
        assert!(matches!(first, DaemonResponse::Ok { .. }), "{first:?}");
        match handle_delegation_request(complete("worker B"), &tracker).await {
            DaemonResponse::Error { message, .. } => {
                assert!(message.contains("already completed"), "{message}");
            }
            other => panic!("expected Error, got {other:?}"),
        }
        let prompt = tracker.read().await.build_handoff_prompt(&id).unwrap();
        assert!(prompt.contains("worker A") && !prompt.contains("worker B"));
    }

    #[tokio::test]
    async fn test_handle_delegation_complete_unknown_id_errors() {
        let tracker = delegation_tracker_handle();
        let resp = handle_delegation_request(
            DaemonRequest::CompleteDelegation {
                delegation_id: "del-does-not-exist".to_string(),
                summary: "x".to_string(),
                tool_trace: vec![],
                diff_summary: None,
            },
            &tracker,
        )
        .await;
        assert!(matches!(resp, DaemonResponse::Error { .. }));
    }

    #[tokio::test]
    async fn test_handle_session_list() {
        let (_tmp, state) = test_state();
        state.create_session("s1".to_string(), None).await.unwrap();
        let resp = handle_session_request(DaemonRequest::ListSessions, &state).await;
        match resp {
            DaemonResponse::Ok { result } => {
                let arr = result.as_array().unwrap();
                assert_eq!(arr.len(), 1);
            }
            _ => panic!("Expected Ok response"),
        }
    }

    #[tokio::test]
    async fn test_handle_session_end() {
        let (_tmp, state) = test_state();
        let session = state
            .create_session("end-test".to_string(), None)
            .await
            .unwrap();
        let req = DaemonRequest::EndSession {
            session_id: session.id.clone(),
            summary: "done".to_string(),
        };
        let resp = handle_session_request(req, &state).await;
        assert!(matches!(resp, DaemonResponse::Ok { .. }));
    }

    #[tokio::test]
    async fn test_handle_session_end_not_found() {
        let (_tmp, state) = test_state();
        let req = DaemonRequest::EndSession {
            session_id: "nonexistent".to_string(),
            summary: "done".to_string(),
        };
        let resp = handle_session_request(req, &state).await;
        // Returns Error when session not found
        assert!(matches!(resp, DaemonResponse::Error { .. }));
    }

    #[tokio::test]
    async fn test_handle_steward_status() {
        let (_tmp, state) = test_state();
        let resp = handle_steward_request(DaemonRequest::StewardStatus, &state).await;
        match resp {
            DaemonResponse::Ok { result } => {
                assert!(result["mode"].as_str().is_some());
                assert!(result["thresholds"].is_object());
                assert!(result["pending_proposals"].as_u64().is_some());
            }
            _ => panic!("Expected Ok response"),
        }
    }

    #[tokio::test]
    async fn test_handle_steward_proposals_list() {
        let (_tmp, state) = test_state();
        let req = DaemonRequest::StewardProposals {
            action: "list".to_string(),
            id: None,
        };
        let resp = handle_steward_request(req, &state).await;
        match resp {
            DaemonResponse::Ok { result } => {
                // Should be an array (possibly empty)
                assert!(result.is_array());
            }
            _ => panic!("Expected Ok response"),
        }
    }

    #[tokio::test]
    async fn test_handle_steward_proposals_unknown_action() {
        let (_tmp, state) = test_state();
        let req = DaemonRequest::StewardProposals {
            action: "invalid".to_string(),
            id: None,
        };
        let resp = handle_steward_request(req, &state).await;
        assert!(matches!(resp, DaemonResponse::Error { .. }));
    }

    #[tokio::test]
    async fn test_handle_steward_memory() {
        let (_tmp, state) = test_state();
        let resp = handle_steward_request(DaemonRequest::StewardMemory, &state).await;
        match resp {
            DaemonResponse::Ok { result } => {
                assert!(result["patterns"].is_array());
                assert!(result["learnings"].is_array());
                assert!(result["stats"].is_object());
            }
            _ => panic!("Expected Ok response"),
        }
    }

    #[tokio::test]
    async fn test_handle_guard_list() {
        let (_tmp, state) = test_state();
        let resp = handle_guard_request(DaemonRequest::GuardList, &state).await;
        match resp {
            DaemonResponse::Ok { result } => {
                let rules = result["rules"].as_array().unwrap();
                // Default config has guardrails enabled with 9 built-in rules
                assert!(!rules.is_empty());
            }
            _ => panic!("Expected Ok response"),
        }
    }

    #[tokio::test]
    async fn test_handle_guard_evaluate_block() {
        let (_tmp, state) = test_state();
        let req = DaemonRequest::GuardEvaluate {
            target: "bash".to_string(),
            action: "git push --force origin main".to_string(),
        };
        let resp = handle_guard_request(req, &state).await;
        match resp {
            DaemonResponse::Ok { result } => {
                // force-push should trigger the built-in block rule
                assert!(result["blocked"].as_bool().unwrap());
            }
            _ => panic!("Expected Ok response"),
        }
    }

    #[tokio::test]
    async fn test_handle_guard_evaluate_clean() {
        let (_tmp, state) = test_state();
        let req = DaemonRequest::GuardEvaluate {
            target: "bash".to_string(),
            action: "cargo test".to_string(),
        };
        let resp = handle_guard_request(req, &state).await;
        match resp {
            DaemonResponse::Ok { result } => {
                assert!(!result["blocked"].as_bool().unwrap());
            }
            _ => panic!("Expected Ok response"),
        }
    }

    #[tokio::test]
    async fn test_handle_plugin_list() {
        crate::plugin::registry::init_global_registry();
        let resp = handle_plugin_request(DaemonRequest::ListPlugins).await;
        match resp {
            DaemonResponse::Ok { result } => {
                assert!(result["context_providers"].is_array());
                assert!(result["action_handlers"].is_array());
            }
            _ => panic!("Expected Ok response"),
        }
    }

    #[tokio::test]
    async fn test_handle_session_track_file() {
        let (_tmp, state) = test_state();
        let session = state
            .create_session("track-test".to_string(), None)
            .await
            .unwrap();
        let req = DaemonRequest::TrackFile {
            session_id: session.id.clone(),
            file_path: "src/main.rs".to_string(),
        };
        let resp = handle_session_request(req, &state).await;
        assert!(matches!(resp, DaemonResponse::Ok { .. }));
        // Verify tracking
        let s = state.get_session(&session.id).await.unwrap().unwrap();
        assert!(s.active_files.contains(&"src/main.rs".to_string()));
    }

    // ── Debug snapshot tests ──────────────────────────────

    #[tokio::test]
    async fn test_handle_debug_snapshot() {
        let (_dir, state) = test_state();
        let registry = crate::tooling::ToolRegistry::with_defaults();
        crate::plugin::registry::init_global_registry();
        let resp = super::super::handlers::handle_debug_snapshot(&state, &registry).await;
        match resp {
            DaemonResponse::Ok { result } => {
                assert_eq!(result["protocol_version"], super::super::PROTOCOL_VERSION);
                assert!(result["pid"].is_number());
                assert_eq!(result["sessions"]["total"], 0);
                assert_eq!(result["sessions"]["active"], 0);
                assert!(result["tools"]["registered"].as_u64().unwrap() > 0);
                assert!(result["guardrails"]["rules"].as_u64().unwrap() > 0);
                assert!(result["plugins"]["context_providers"].is_number());
            }
            _ => panic!("Expected Ok response"),
        }
    }

    // ── Startup fallbacks (review P3-7) ──────────────────

    fn state_in_project(tmp: &tempfile::TempDir) -> std::sync::Arc<crate::state::State> {
        let impulse_dir = tmp.path().join(".impulse");
        std::fs::create_dir_all(&impulse_dir).unwrap();
        std::sync::Arc::new(crate::state::State::new(impulse_dir).unwrap())
    }

    /// An invalid manifest in `tools.d` dropped every external tool without
    /// a word; the reason is now kept for `start` to log.
    #[tokio::test]
    async fn test_new_records_why_external_tools_were_not_loaded() {
        use super::super::Daemon;
        let tmp = tempfile::TempDir::new().unwrap();
        let tools_dir = tmp.path().join(".impulse").join("tools.d");
        std::fs::create_dir_all(&tools_dir).unwrap();
        std::fs::write(tools_dir.join("broken.json"), "{ not json").unwrap();

        let daemon = Daemon::new(state_in_project(&tmp));
        assert!(
            daemon
                .startup_warnings()
                .iter()
                .any(|w| w.contains("were not loaded") && w.contains("tools.d")),
            "{:?}",
            daemon.startup_warnings()
        );
    }

    #[tokio::test]
    async fn test_new_without_fallbacks_has_no_startup_warnings() {
        use super::super::Daemon;
        let tmp = tempfile::TempDir::new().unwrap();
        let daemon = Daemon::new(state_in_project(&tmp));
        assert!(
            daemon.startup_warnings().is_empty(),
            "{:?}",
            daemon.startup_warnings()
        );
    }

    /// Round 3 on d2789af: lock emulation on some network filesystems
    /// reports a held lock as EACCES, which read as "flock unsupported" and
    /// started a second daemon unlocked. Unknown errors refuse to start.
    #[test]
    fn test_classify_lock_failure_holds_eacces_and_refuses_the_unknown() {
        use super::super::{classify_lock_failure, LockFailure};
        assert_eq!(
            classify_lock_failure(Some(libc::EWOULDBLOCK)),
            LockFailure::Held
        );
        assert_eq!(classify_lock_failure(Some(libc::EACCES)), LockFailure::Held);
        assert_eq!(
            classify_lock_failure(Some(libc::ENOTSUP)),
            LockFailure::Unsupported
        );
        assert_eq!(
            classify_lock_failure(Some(libc::ENOLCK)),
            LockFailure::Unsupported
        );
        assert_eq!(classify_lock_failure(Some(libc::EIO)), LockFailure::Other);
        assert_eq!(classify_lock_failure(None), LockFailure::Other);
    }

    /// Refutation review of dddee6d (suspected): ownership rested on a
    /// connect() check alone. A held lock now stops a second daemon before it
    /// touches the socket or reconciles anything.
    #[tokio::test]
    async fn test_start_refuses_while_another_daemon_holds_the_lock() {
        use super::super::{acquire_daemon_lock, Daemon};
        let tmp = tempfile::TempDir::new().unwrap();
        let daemon = Daemon::new(state_in_project(&tmp));
        let lock_path = daemon.socket_path().parent().unwrap().join("daemon.lock");
        std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        let held = acquire_daemon_lock(&lock_path)
            .expect("the first holder gets the lock")
            .expect("flock is supported here");

        let result = tokio::time::timeout(std::time::Duration::from_secs(5), daemon.start())
            .await
            .expect("start must refuse at once, not run");
        let err = result.unwrap_err();
        assert!(err.to_string().contains("already running"), "{err}");
        assert!(
            !daemon.socket_path().exists(),
            "a refused daemon must not bind"
        );
        assert!(
            !tmp.path().join(".impulse/project.json").exists(),
            "a refused daemon must not create the project identity"
        );

        drop(held);
        // A child another test forks in this process holds a copy of the
        // descriptor until it execs (files are close-on-exec), so the release
        // can lag the drop by a moment.
        let mut again = acquire_daemon_lock(&lock_path);
        for _ in 0..100 {
            if matches!(again, Ok(Some(_))) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            again = acquire_daemon_lock(&lock_path);
        }
        assert!(
            matches!(again, Ok(Some(_))),
            "released with its holder: {again:?}"
        );
    }

    /// Poll (every 20 ms, up to 10 s) until `done` holds while `start` runs.
    /// `None` once it holds; `Some(result)` if `start` returned first. Panics
    /// when the wait runs out. `start` is dropped (the daemon stops serving
    /// and releases its lock) when this returns.
    async fn run_daemon_until(
        start: impl std::future::Future<Output = anyhow::Result<()>>,
        what: &str,
        mut done: impl FnMut() -> bool,
    ) -> Option<anyhow::Result<()>> {
        let wait = async {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            while !done() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for {what}"
                );
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        };
        tokio::select! {
            result = start => Some(result),
            () = wait => None,
        }
    }

    /// Whether a daemon is accepting connections on `socket`.
    fn daemon_is_serving(socket: &std::path::Path) -> bool {
        std::os::unix::net::UnixStream::connect(socket).is_ok()
    }

    /// ADR-0025 rule 1: daemon start mints `.impulse/project.json` when it is
    /// missing and keeps it on the next start; the running daemon accepts it.
    #[tokio::test]
    async fn test_start_creates_the_project_identity_once() {
        use super::super::Daemon;
        let tmp = tempfile::TempDir::new().unwrap();
        let identity_path = tmp.path().join(".impulse/project.json");
        let state = state_in_project(&tmp);
        assert!(state.project_identity().is_none());
        assert!(!identity_path.exists());

        let daemon = Daemon::new(state.clone());
        let early = run_daemon_until(daemon.start(), "the project identity", || {
            identity_path.exists() && state.project_identity().is_some()
        })
        .await;
        assert!(early.is_none(), "the daemon stopped early: {early:?}");
        drop(daemon);
        let first = crate::state::project_identity::load(&tmp.path().join(".impulse"))
            .unwrap()
            .expect("daemon start creates the identity");
        assert_eq!(state.project_identity(), Some(first.clone()));
        assert!(state
            .list_governed_tasks(first.project_id().as_str())
            .is_ok());

        let reopened = state_in_project(&tmp);
        assert_eq!(reopened.project_identity(), Some(first.clone()));
        // Past the identity step once it serves. A child another test forks
        // in this process holds a copy of the first daemon's lock descriptor
        // until it execs, so the release can lag the drop by a moment.
        let mut attempts = 0;
        loop {
            let daemon = Daemon::new(reopened.clone());
            let socket = daemon.socket_path().clone();
            match run_daemon_until(daemon.start(), "the daemon to serve", || {
                daemon_is_serving(&socket)
            })
            .await
            {
                None => break,
                Some(Err(error))
                    if format!("{error:#}").contains("lock held") && attempts < 100 =>
                {
                    attempts += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                Some(other) => panic!("the daemon stopped before serving: {other:?}"),
            }
        }
        assert_eq!(reopened.project_identity(), Some(first));
    }

    /// A corrupt identity file is reported and left alone; the daemon still
    /// starts.
    #[tokio::test]
    async fn test_start_survives_a_corrupt_project_identity() {
        use super::super::Daemon;
        let tmp = tempfile::TempDir::new().unwrap();
        let identity_path = tmp.path().join(".impulse/project.json");
        let state = state_in_project(&tmp);
        std::fs::write(&identity_path, b"not json").unwrap();
        let daemon = Daemon::new(state.clone());
        let socket = daemon.socket_path().clone();
        let early = run_daemon_until(daemon.start(), "the daemon to serve", || {
            daemon_is_serving(&socket)
        })
        .await;
        assert!(
            early.is_none(),
            "the daemon should be serving, got {early:?}"
        );
        assert_eq!(std::fs::read(&identity_path).unwrap(), b"not json");
        assert!(state.project_identity().is_none());
        assert!(state
            .project_identity_error()
            .is_some_and(|error| error.contains("project.json")));
    }

    // ── Stale socket detection tests ─────────────────────

    #[tokio::test]
    async fn test_stale_socket_cleanup() {
        use super::super::Daemon;
        let (_dir, state) = test_state();
        let daemon = Daemon::new(state);
        let socket_path = daemon.socket_path().clone();
        let pid_path = socket_path.with_extension("pid");

        // Create fake stale socket file (no listener)
        tokio::fs::create_dir_all(socket_path.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&socket_path, b"stale").await.unwrap();
        tokio::fs::write(&pid_path, "99999999").await.unwrap(); // non-existent PID

        assert!(socket_path.exists());
        assert!(pid_path.exists());

        // Start should clean up stale socket and succeed
        // We can't fully start (it would block), but we can verify the cleanup logic
        // by checking that start doesn't bail with "already running"
        let start_result =
            tokio::time::timeout(std::time::Duration::from_millis(500), daemon.start()).await;

        // The start will either succeed (and timeout because it loops) or fail for a non-stale reason
        match start_result {
            Ok(Ok(())) => {} // loop exited normally (shouldn't happen but fine)
            Ok(Err(e)) => {
                // Should NOT be "already running" — that means stale detection failed
                assert!(
                    !e.to_string().contains("already running"),
                    "Stale socket not cleaned up: {}",
                    e
                );
            }
            Err(_timeout) => {
                // Timed out = daemon started listening successfully (expected)
                // Verify stale files were cleaned up
                use std::os::unix::fs::PermissionsExt;

                assert!(
                    !pid_path.exists() || {
                        // New PID file should contain our PID
                        let pid = tokio::fs::read_to_string(&pid_path).await.unwrap();
                        pid.trim() == std::process::id().to_string()
                    }
                );
                assert_eq!(
                    tokio::fs::metadata(socket_path.parent().unwrap())
                        .await
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o700
                );
                assert_eq!(
                    tokio::fs::metadata(&socket_path)
                        .await
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600
                );
                assert_eq!(
                    tokio::fs::metadata(&pid_path)
                        .await
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600
                );
            }
        }
    }

    #[test]
    fn test_pid_file_path_derived_from_socket() {
        let socket_path = PathBuf::from("/tmp/test/impulse.sock");
        let pid_path = socket_path.with_extension("pid");
        assert_eq!(pid_path, PathBuf::from("/tmp/test/impulse.pid"));
    }

    // ── Conflict resolver IPC tests (Task 20) ──────────────────────────────

    #[test]
    fn test_get_conflict_history_request_roundtrip() {
        let req = DaemonRequest::GetConflictHistory;
        let json = serde_json::to_string(&req).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, DaemonRequest::GetConflictHistory));
    }

    #[test]
    fn test_clear_resolved_conflicts_request_roundtrip() {
        let req = DaemonRequest::ClearResolvedConflicts;
        let json = serde_json::to_string(&req).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, DaemonRequest::ClearResolvedConflicts));
    }

    #[test]
    fn test_conflict_history_empty_response() {
        // Simulate what the handler returns for an empty ConflictResolver
        let resolver = crate::agent::coordinator::ConflictResolver::new();
        let history = resolver.get_resolution_history();
        assert!(history.is_empty());

        // Verify it serializes to the expected Ok response
        let response = super::super::protocol::respond_ok(&history);
        match response {
            DaemonResponse::Ok { result } => {
                let arr = result.as_array().unwrap();
                assert!(arr.is_empty());
            }
            _ => panic!("Expected Ok response"),
        }
    }

    #[test]
    fn test_clear_resolved_conflicts_response() {
        // Simulate what the handler returns after clearing
        let response = super::super::protocol::respond_ok(&serde_json::json!({"cleared": true}));
        match response {
            DaemonResponse::Ok { result } => {
                assert_eq!(result["cleared"], true);
            }
            _ => panic!("Expected Ok response"),
        }
    }

    #[test]
    fn test_backward_compat_old_json_without_conflict_variants() {
        // Old clients that don't know about GetConflictHistory / ClearResolvedConflicts
        // should still be able to parse other request types
        let old_json = r#"{"type":"Ping"}"#;
        let parsed: DaemonRequest = serde_json::from_str(old_json).unwrap();
        assert!(matches!(parsed, DaemonRequest::Ping));

        let old_json = r#"{"type":"Status"}"#;
        let parsed: DaemonRequest = serde_json::from_str(old_json).unwrap();
        assert!(matches!(parsed, DaemonRequest::Status));

        let old_json = r#"{"type":"GuardList"}"#;
        let parsed: DaemonRequest = serde_json::from_str(old_json).unwrap();
        assert!(matches!(parsed, DaemonRequest::GuardList));
    }

    // ── Agent specialized IPC tests (Task 23) ─────────────────────────────

    #[test]
    fn test_agent_review_code_request_serde() {
        let req = DaemonRequest::AgentReviewCode {
            file_path: "src/main.rs".to_string(),
            diff: "+ let x = 42;\n- let x = 0;".to_string(),
            insights: Vec::new(),
        };
        let json = serde_json::to_string(&req).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        match parsed {
            DaemonRequest::AgentReviewCode {
                file_path,
                diff,
                insights,
            } => {
                assert_eq!(file_path, "src/main.rs");
                assert!(diff.contains("let x = 42"));
                assert!(insights.is_empty());
            }
            _ => panic!("Expected AgentReviewCode"),
        }
    }

    #[test]
    fn test_agent_analyze_error_request_serde() {
        let req = DaemonRequest::AgentAnalyzeError {
            error_text: "error[E0502]: cannot borrow `x` as mutable".to_string(),
            context: "pane-1".to_string(),
            insights: Vec::new(),
        };
        let json = serde_json::to_string(&req).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        match parsed {
            DaemonRequest::AgentAnalyzeError {
                error_text,
                context,
                insights,
            } => {
                assert!(error_text.contains("E0502"));
                assert_eq!(context, "pane-1");
                assert!(insights.is_empty());
            }
            _ => panic!("Expected AgentAnalyzeError"),
        }
    }

    #[test]
    fn test_agent_summarize_pane_request_serde() {
        let req = DaemonRequest::AgentSummarizePane {
            pane_id: 3,
            raw_output: "Modified src/lib.rs, ran cargo test, 5 passing".to_string(),
            insights: Vec::new(),
        };
        let json = serde_json::to_string(&req).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        match parsed {
            DaemonRequest::AgentSummarizePane {
                pane_id,
                raw_output,
                insights,
            } => {
                assert_eq!(pane_id, 3);
                assert!(raw_output.contains("cargo test"));
                assert!(insights.is_empty());
            }
            _ => panic!("Expected AgentSummarizePane"),
        }
    }

    #[test]
    fn test_agent_specialized_request_roundtrip() {
        let requests = vec![
            DaemonRequest::AgentReviewCode {
                file_path: "src/daemon/protocol.rs".to_string(),
                diff: "+++ new line".to_string(),
                insights: Vec::new(),
            },
            DaemonRequest::AgentAnalyzeError {
                error_text: "thread 'main' panicked".to_string(),
                context: "integration-test".to_string(),
                insights: Vec::new(),
            },
            DaemonRequest::AgentSummarizePane {
                pane_id: 1,
                raw_output: "cargo build succeeded".to_string(),
                insights: Vec::new(),
            },
        ];

        for request in requests {
            let json = serde_json::to_string(&request).unwrap();
            let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
            assert_eq!(serde_json::to_string(&parsed).unwrap(), json);
        }
    }

    #[test]
    fn test_agent_review_code_backward_compat_no_insights() {
        // Old clients that don't send insights should still parse
        let json =
            r#"{"type":"AgentReviewCode","data":{"file_path":"src/lib.rs","diff":"+ added"}}"#;
        let parsed: DaemonRequest = serde_json::from_str(json).unwrap();
        match parsed {
            DaemonRequest::AgentReviewCode {
                file_path,
                diff,
                insights,
            } => {
                assert_eq!(file_path, "src/lib.rs");
                assert_eq!(diff, "+ added");
                assert!(insights.is_empty(), "insights should default to empty vec");
            }
            _ => panic!("Expected AgentReviewCode"),
        }
    }

    #[test]
    fn test_agent_analyze_error_backward_compat_no_insights() {
        let json =
            r#"{"type":"AgentAnalyzeError","data":{"error_text":"panic!","context":"test"}}"#;
        let parsed: DaemonRequest = serde_json::from_str(json).unwrap();
        match parsed {
            DaemonRequest::AgentAnalyzeError {
                error_text,
                context,
                insights,
            } => {
                assert_eq!(error_text, "panic!");
                assert_eq!(context, "test");
                assert!(insights.is_empty(), "insights should default to empty vec");
            }
            _ => panic!("Expected AgentAnalyzeError"),
        }
    }

    #[test]
    fn test_agent_summarize_pane_backward_compat_minimal() {
        // Minimum required: pane_id — raw_output and insights default
        let json = r#"{"type":"AgentSummarizePane","data":{"pane_id":5}}"#;
        let parsed: DaemonRequest = serde_json::from_str(json).unwrap();
        match parsed {
            DaemonRequest::AgentSummarizePane {
                pane_id,
                raw_output,
                insights,
            } => {
                assert_eq!(pane_id, 5);
                assert!(raw_output.is_empty(), "raw_output should default to empty");
                assert!(insights.is_empty(), "insights should default to empty vec");
            }
            _ => panic!("Expected AgentSummarizePane"),
        }
    }

    #[test]
    fn test_agent_specialized_json_structure() {
        // Verify the JSON wire format for each new request type
        let review = DaemonRequest::AgentReviewCode {
            file_path: "f.rs".to_string(),
            diff: "d".to_string(),
            insights: Vec::new(),
        };
        let val: serde_json::Value = serde_json::to_value(&review).unwrap();
        assert_eq!(val["type"], "AgentReviewCode");
        assert_eq!(val["data"]["file_path"], "f.rs");
        assert_eq!(val["data"]["diff"], "d");

        let error = DaemonRequest::AgentAnalyzeError {
            error_text: "e".to_string(),
            context: "c".to_string(),
            insights: Vec::new(),
        };
        let val: serde_json::Value = serde_json::to_value(&error).unwrap();
        assert_eq!(val["type"], "AgentAnalyzeError");
        assert_eq!(val["data"]["error_text"], "e");
        assert_eq!(val["data"]["context"], "c");

        let summary = DaemonRequest::AgentSummarizePane {
            pane_id: 7,
            raw_output: "out".to_string(),
            insights: Vec::new(),
        };
        let val: serde_json::Value = serde_json::to_value(&summary).unwrap();
        assert_eq!(val["type"], "AgentSummarizePane");
        assert_eq!(val["data"]["pane_id"], 7);
        assert_eq!(val["data"]["raw_output"], "out");
    }

    #[test]
    fn test_backward_compat_old_json_without_agent_specialized_variants() {
        // Old clients that don't know about the new variants should
        // still be able to parse all existing request types
        let old_json = r#"{"type":"Ping"}"#;
        let parsed: DaemonRequest = serde_json::from_str(old_json).unwrap();
        assert!(matches!(parsed, DaemonRequest::Ping));

        let old_json = r#"{"type":"AgentAssist","data":{"prompt":"help","context":null}}"#;
        let parsed: DaemonRequest = serde_json::from_str(old_json).unwrap();
        assert!(matches!(parsed, DaemonRequest::AgentAssist { .. }));
    }

    // -- GetConflictHistory / ClearResolvedConflicts IPC tests (Task 20) ---------

    #[test]
    fn test_get_conflict_history_serialization() {
        let req = DaemonRequest::GetConflictHistory;
        let json = serde_json::to_string(&req).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, DaemonRequest::GetConflictHistory));
    }

    #[test]
    fn test_clear_resolved_conflicts_serialization() {
        let req = DaemonRequest::ClearResolvedConflicts;
        let json = serde_json::to_string(&req).unwrap();
        let parsed: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert!(matches!(parsed, DaemonRequest::ClearResolvedConflicts));
    }

    #[test]
    fn test_conflict_resolver_history_via_ipc_types() {
        // Simulate the IPC flow: create conflicts, resolve them, verify history
        use crate::agent::coordinator::{ConflictResolution, ConflictResolver};
        use crate::context_lifecycle::types::{ExtractedInsight, InsightType};

        let mut resolver = ConflictResolver::new();

        // Create conflict insights (two panes editing the same file)
        let insights = vec![
            ExtractedInsight {
                pane_id: 1,
                agent_kind: crate::context_lifecycle::types::AgentKind::ClaudeCode,
                timestamp: chrono::Utc::now(),
                insight_type: InsightType::FileModified,
                content: "src/main.rs".to_string(),
                intent: None,
            },
            ExtractedInsight {
                pane_id: 2,
                agent_kind: crate::context_lifecycle::types::AgentKind::OpenCode,
                timestamp: chrono::Utc::now(),
                insight_type: InsightType::FileModified,
                content: "src/main.rs".to_string(),
                intent: None,
            },
        ];

        // Detect and add conflicts
        let recs = resolver.detect_and_add_conflicts(&insights);
        assert_eq!(recs.len(), 1);

        // History should be empty before resolution
        assert!(resolver.get_resolution_history().is_empty());

        // Resolve the conflict
        let resolved = resolver.resolve_conflict("src/main.rs", ConflictResolution::Merge);
        assert!(resolved);

        // History should now have one entry
        let history = resolver.get_resolution_history();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].file_path, "src/main.rs");
        assert!(matches!(history[0].resolution, ConflictResolution::Merge));

        // Verify it serializes cleanly for IPC transport
        let json = serde_json::to_value(history).unwrap();
        assert!(json.is_array());
        assert_eq!(json.as_array().unwrap().len(), 1);
        assert_eq!(json[0]["file_path"], "src/main.rs");
        assert_eq!(json[0]["resolution"], "merge");
    }

    #[test]
    fn test_conflict_resolver_clear_resolved_via_ipc_types() {
        use crate::agent::coordinator::{ConflictResolution, ConflictResolver};
        use crate::context_lifecycle::types::{ExtractedInsight, InsightType};

        let mut resolver = ConflictResolver::new();

        let insights = vec![
            ExtractedInsight {
                pane_id: 1,
                agent_kind: crate::context_lifecycle::types::AgentKind::ClaudeCode,
                timestamp: chrono::Utc::now(),
                insight_type: InsightType::FileModified,
                content: "src/lib.rs".to_string(),
                intent: None,
            },
            ExtractedInsight {
                pane_id: 2,
                agent_kind: crate::context_lifecycle::types::AgentKind::OpenCode,
                timestamp: chrono::Utc::now(),
                insight_type: InsightType::FileModified,
                content: "src/lib.rs".to_string(),
                intent: None,
            },
        ];

        resolver.detect_and_add_conflicts(&insights);

        // Resolve and clear
        resolver.resolve_conflict("src/lib.rs", ConflictResolution::AcceptTheirs);
        assert_eq!(resolver.get_resolved_conflicts().len(), 1);

        resolver.clear_resolved();
        assert!(resolver.get_resolved_conflicts().is_empty());
        // Unresolved should also be empty since the only conflict was resolved
        assert!(resolver.get_unresolved_conflicts().is_empty());

        // History persists even after clear (clear only removes tracked conflicts)
        assert_eq!(resolver.get_resolution_history().len(), 1);
    }

    #[test]
    fn test_conflict_history_empty_returns_empty_array() {
        use crate::agent::coordinator::ConflictResolver;

        let resolver = ConflictResolver::new();
        let history = resolver.get_resolution_history();
        assert!(history.is_empty());

        // Verify empty serialization is a valid JSON array
        let json = serde_json::to_value(history).unwrap();
        assert!(json.is_array());
        assert_eq!(json.as_array().unwrap().len(), 0);
    }

    /// ADR-0023: the maintenance task's first pass runs immediately, so a
    /// restarted daemon purges rows that expired while it was down, and a
    /// project with no blackboard is never given one.
    #[tokio::test]
    async fn test_blackboard_maintenance_purges_on_startup_and_creates_nothing() {
        let with_board = tempfile::TempDir::new().unwrap();
        {
            let board = crate::blackboard::Blackboard::open(with_board.path()).unwrap();
            let entry = |task_id, ttl_seconds| crate::blackboard::NewEntry {
                task_id,
                payload: b"x",
                content_type: "text/plain",
                ttl_seconds,
                metadata: serde_json::Value::Null,
            };
            board.put(entry("kept", None)).unwrap();
            // Written with a creation time long past: a row that expired
            // while the daemon was down.
            board.put_at(entry("stale", Some(1)), 1_000).unwrap();
        }
        let raw_rows = |dir: &std::path::Path| -> i64 {
            rusqlite::Connection::open(crate::blackboard::db_path(dir))
                .unwrap()
                .query_row("SELECT COUNT(*) FROM blackboard", [], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(raw_rows(with_board.path()), 2, "stale row is on disk");
        let empty = tempfile::TempDir::new().unwrap();

        let tasks = [
            super::super::spawn_blackboard_maintenance(
                with_board.path().to_path_buf(),
                std::time::Duration::from_millis(20),
            ),
            super::super::spawn_blackboard_maintenance(
                empty.path().to_path_buf(),
                std::time::Duration::from_millis(20),
            ),
        ];
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        for task in &tasks {
            assert!(!task.is_finished(), "maintenance keeps running");
            task.abort();
        }

        assert_eq!(
            raw_rows(with_board.path()),
            1,
            "the startup pass deleted the expired row"
        );
        assert!(
            !crate::blackboard::db_path(empty.path()).exists(),
            "the daemon must not create a blackboard in a project without one"
        );
    }
}
