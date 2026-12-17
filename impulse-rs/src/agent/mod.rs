//! Impulse Agent — a coordinating AI that augments other agents' coding progress.
//!
//! The Impulse Agent can operate in two modes:
//! 1. **API mode**: Direct LLM API calls (Anthropic, OpenAI, Minimax) using an API key
//! 2. **Harness mode**: Delegates to a CLI harness (Claude Code, OpenCode, Codex, Gemini) via subprocess
//!
//! The agent reads context from all panes via the context lifecycle extractor,
//! detects coordination needs, and generates actionable recommendations.

pub mod coordinator;
pub mod harness;
pub mod prompts;
pub mod step_model;

use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

// Re-export LLM types for backward compatibility.
use crate::context_lifecycle::types::ExtractedInsight;
use crate::error::{AgentError, AgentResult};
pub use crate::llm_backends::anthropic::{AnthropicProvider, MinimaxProvider, OpenAiProvider};
pub use crate::llm_backends::{Agent, LlmProvider};

const GOVERNED_MODEL_SLUG_CHARS: usize = 64;

fn governed_api_actor_id(provider: ImpulseProvider, resolved_model: &str) -> String {
    // Keep a bounded human-readable hint while binding provenance to the exact
    // request model. `sanitize_id` alone is intentionally lossy and can map
    // distinct provider model identifiers to the same slug.
    let model_slug = impulse_ops::sanitize_id(resolved_model)
        .chars()
        .take(GOVERNED_MODEL_SLUG_CHARS)
        .collect::<String>();
    let model_digest = Sha256::digest(resolved_model.as_bytes());
    format!(
        "impulse-agent:api:{}:{model_slug}:sha256-{model_digest:x}",
        provider.as_str()
    )
}

/// Wall-clock budget for a single harness CLI subprocess call
/// (`harness::harness_query_structured`'s `tokio::process::Command::output()`).
///
/// Mirrors `tooling::builtin::bash_exec::DEFAULT_TIMEOUT_SECS` (30s) and
/// `llm_backends::DEFAULT_TOOL_LOOP_TIMEOUT` (180s) as prior art for bounding
/// subprocess/provider calls in this codebase, but set higher than
/// `bash_exec`'s default: a harness invocation (`claude --print "..."`,
/// `codex exec "..."`, etc.) round-trips through a full LLM turn plus that
/// harness's own tool use, which is plausibly much slower than an arbitrary
/// shell command. 120s was chosen as a middle ground between `bash_exec`'s
/// 30s and the REPL tool loop's 180s wall-clock budget.
pub const DEFAULT_HARNESS_TIMEOUT: Duration = Duration::from_secs(120);

/// The most of a harness CLI's stdout (its reply) and stderr that is kept.
/// `wait_with_output` kept everything the CLI wrote, so a runaway harness
/// grew this process's memory until the timeout.
const MAX_HARNESS_STDOUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_HARNESS_STDERR_BYTES: usize = 64 * 1024;
use coordinator::Recommendation;

/// The LLM provider to use for the Impulse Agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImpulseProvider {
    Anthropic,
    OpenAi,
    Minimax,
}

impl ImpulseProvider {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "anthropic" | "claude" => Some(Self::Anthropic),
            "openai" | "gpt" => Some(Self::OpenAi),
            "minimax" => Some(Self::Minimax),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::Minimax => "minimax",
        }
    }

    /// Default model for this provider.
    ///
    /// Checks `IMPULSE_MODEL` env var first (user override), then falls back
    /// to a compiled default. Returns an owned `String` because the env var
    /// path produces heap-allocated data.
    pub fn default_model(self) -> String {
        if let Ok(model) = std::env::var("IMPULSE_MODEL") {
            if !model.is_empty() {
                return model;
            }
        }
        match self {
            Self::Anthropic => "claude-sonnet-4-6".to_string(),
            Self::OpenAi => "gpt-4o".to_string(),
            Self::Minimax => "abab6.5s-chat".to_string(),
        }
    }

    /// Resolve an API key from config or environment variables.
    pub fn resolve_api_key(self, configured_key: Option<&str>) -> Option<String> {
        if let Some(key) = configured_key {
            if !key.is_empty() {
                return Some(key.to_string());
            }
        }
        // Fall back to environment variables
        match self {
            Self::Anthropic => std::env::var("ANTHROPIC_API_KEY")
                .or_else(|_| std::env::var("CLAUDE_API_KEY"))
                .ok(),
            Self::OpenAi => std::env::var("OPENAI_API_KEY").ok(),
            Self::Minimax => std::env::var("MINIMAX_API_KEY").ok(),
        }
    }
}

/// The harness mode — delegates to a CLI coding agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ImpulseHarness {
    ClaudeCode,
    OpenCode,
    Codex,
    Gemini,
}

impl ImpulseHarness {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "claude-code" | "claude" => Some(Self::ClaudeCode),
            "opencode" | "open-code" => Some(Self::OpenCode),
            "codex" => Some(Self::Codex),
            "gemini" | "antigravity" => Some(Self::Gemini),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::OpenCode => "opencode",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
        }
    }

    pub fn command(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude",
            Self::OpenCode => "opencode",
            Self::Codex => "codex",
            Self::Gemini => "gemini",
        }
    }

    /// Leading CLI args that put the harness into non-interactive
    /// (single-prompt, print-to-stdout) mode. The combined prompt is appended
    /// as the final positional argument by the caller.
    ///
    /// Each agent CLI has its own entry point for this:
    /// - Claude Code: `claude --print "<prompt>"`
    /// - OpenCode:    `opencode run "<prompt>"`
    /// - Codex:       `codex exec "<prompt>"`
    /// - Gemini:      `gemini -p "<prompt>"`
    pub fn invocation_args(self) -> &'static [&'static str] {
        match self {
            Self::ClaudeCode => &["--print"],
            Self::OpenCode => &["run"],
            Self::Codex => &["exec"],
            Self::Gemini => &["-p"],
        }
    }
}

/// Operating mode for the Impulse Agent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum AgentMode {
    /// Direct API calls to an LLM provider.
    Api {
        provider: ImpulseProvider,
        model: Option<String>,
    },
    /// Delegate to a CLI harness (Claude Code, OpenCode, Codex, Gemini).
    Harness { harness: ImpulseHarness },
    /// Agent is disabled.
    #[default]
    Disabled,
}

/// Configuration for the Impulse Agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImpulseAgentConfig {
    /// Operating mode.
    pub mode: AgentMode,
    /// API key (for API mode). If None, falls back to env vars.
    #[serde(default, skip_serializing)]
    pub api_key: Option<String>,
    /// Whether to automatically review cross-pane activity.
    pub auto_review: bool,
    /// Whether to automatically coordinate cross-pane conflicts.
    pub auto_coordinate: bool,
    /// Minimum number of insights before triggering a review.
    pub review_threshold: usize,
    /// Maximum tokens to use per agent request.
    pub max_tokens: u32,
    /// Temperature for LLM requests.
    pub temperature: f32,
    /// Optional escalate model after verifier/attestation failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalate_model: Option<String>,
}

impl Default for ImpulseAgentConfig {
    fn default() -> Self {
        Self {
            mode: AgentMode::Disabled,
            api_key: None,
            auto_review: false,
            auto_coordinate: false,
            review_threshold: 5,
            // The API agent's requests used 4096 before they honoured this
            // setting; harness and governed requests had used the setting.
            max_tokens: 4096,
            temperature: 0.3,
            escalate_model: None,
        }
    }
}

impl ImpulseAgentConfig {
    /// Create a config for API mode with a specific provider.
    pub fn api(provider: ImpulseProvider) -> Self {
        Self {
            mode: AgentMode::Api {
                provider,
                model: None,
            },
            ..Default::default()
        }
    }

    /// Create a config for harness mode.
    pub fn harness(harness: ImpulseHarness) -> Self {
        Self {
            mode: AgentMode::Harness { harness },
            ..Default::default()
        }
    }

    /// Set the API key.
    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }

    /// Set the model (API mode only).
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        if let AgentMode::Api {
            model: ref mut model_field,
            ..
        } = self.mode
        {
            *model_field = Some(model.into());
        }
        self
    }

    /// Enable auto-review.
    pub fn with_auto_review(mut self) -> Self {
        self.auto_review = true;
        self
    }

    /// Enable auto-coordination.
    pub fn with_auto_coordinate(mut self) -> Self {
        self.auto_coordinate = true;
        self
    }

    /// Set the optional escalate model used after verifier/attestation failure.
    pub fn with_escalate_model(mut self, model: impl Into<String>) -> Self {
        let trimmed = model.into();
        let trimmed = trimmed.trim();
        self.escalate_model = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        };
        self
    }

    /// Check if the agent is enabled.
    pub fn is_enabled(&self) -> bool {
        !matches!(self.mode, AgentMode::Disabled)
    }
}

/// Maximum number of session history turns to retain.
/// Keeps memory bounded — each turn is a (prompt, response) pair.
const MAX_SESSION_HISTORY: usize = 5;

/// Maximum length for a prompt stored in session history.
const MAX_HISTORY_PROMPT_LEN: usize = 200;

/// Maximum length for a response stored in session history.
const MAX_HISTORY_RESPONSE_LEN: usize = 500;

/// Truncate a string to `max_len` characters, appending "..." if truncated.
fn truncate(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        s.to_string()
    } else {
        // Find a char boundary at or before max_len to avoid splitting multi-byte chars
        let mut end = max_len;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &s[..end])
    }
}

/// The Impulse Agent — coordinates across agent panes using LLM intelligence.
pub struct ImpulseAgent {
    config: ImpulseAgentConfig,
    /// Direct executable injection for subprocess tests. Production always
    /// resolves the command from [`ImpulseHarness::command`].
    #[cfg(test)]
    harness_command_override: Option<std::path::PathBuf>,
    /// Internal Agent instance (for API mode).
    inner: Option<Agent>,
    /// Recent recommendations generated.
    recommendations: Vec<Recommendation>,
    /// Latest pane summaries from full coordination.
    pane_summaries: Vec<(String, Vec<String>)>,
    /// Session conversation history (bounded to last N turns).
    /// Each entry is a (prompt, response) pair, truncated for memory safety.
    session_history: Vec<(String, String)>,
}

impl ImpulseAgent {
    /// Create a new ImpulseAgent from configuration.
    pub fn new(config: ImpulseAgentConfig) -> AgentResult<Self> {
        let inner = match &config.mode {
            AgentMode::Api { provider, model } => {
                let api_key = provider
                    .resolve_api_key(config.api_key.as_deref())
                    .ok_or_else(|| AgentError::MissingApiKey {
                        provider: provider.as_str().to_string(),
                    })?;

                let llm_provider: Box<dyn LlmProvider> = match provider {
                    ImpulseProvider::Anthropic => Box::new(AnthropicProvider::new(api_key)),
                    ImpulseProvider::OpenAi => Box::new(OpenAiProvider::new(api_key)),
                    ImpulseProvider::Minimax => Box::new(MinimaxProvider::new(api_key)),
                };

                let model_name = model.clone().unwrap_or_else(|| provider.default_model());

                let mut agent = Agent::new(
                    "impulse-agent".to_string(),
                    "Impulse Agent".to_string(),
                    llm_provider,
                    Some(model_name),
                    None, // System prompt set per-request
                );
                agent.step_context.escalate_model = config.escalate_model.clone();
                agent.temperature = config.temperature;
                agent.max_tokens = Some(config.max_tokens);
                Some(agent)
            }
            AgentMode::Harness { .. } => None, // CLI harness doesn't use Agent
            AgentMode::Disabled => None,
        };

        Ok(Self {
            config,
            #[cfg(test)]
            harness_command_override: None,
            inner,
            recommendations: Vec::new(),
            pane_summaries: Vec::new(),
            session_history: Vec::new(),
        })
    }

    /// Construct an API-mode agent around a deterministic provider for
    /// in-crate lifecycle tests. Production construction must continue to
    /// flow through [`Self::new`] so provider credentials and configuration
    /// are resolved normally.
    #[cfg(test)]
    pub(crate) fn with_test_provider(provider: Box<dyn LlmProvider>) -> Self {
        let model = provider.default_model().to_string();
        let config = ImpulseAgentConfig {
            mode: AgentMode::Api {
                provider: ImpulseProvider::Anthropic,
                // Keep the raw configuration unresolved so governed
                // provenance tests exercise the production `model=None`
                // path. `Agent::new` owns the resolved model actually sent
                // to the provider.
                model: None,
            },
            ..ImpulseAgentConfig::default()
        };
        let mut inner = Agent::new(
            "impulse-agent-test".to_string(),
            "Impulse Agent Test".to_string(),
            provider,
            Some(model),
            None,
        );
        // As `Self::new` does, so tests send what production sends.
        inner.temperature = config.temperature;
        inner.max_tokens = Some(config.max_tokens);
        Self {
            config,
            harness_command_override: None,
            inner: Some(inner),
            recommendations: Vec::new(),
            pane_summaries: Vec::new(),
            session_history: Vec::new(),
        }
    }

    /// Inject an exact harness executable for subprocess tests without
    /// mutating process-global `PATH` seen by parallel discovery tests.
    #[cfg(test)]
    fn with_test_harness_command(mut self, command: impl Into<std::path::PathBuf>) -> Self {
        self.harness_command_override = Some(command.into());
        self
    }

    #[cfg(test)]
    fn inner_agent_mut(&mut self) -> Option<&mut Agent> {
        self.inner.as_mut()
    }

    fn resolve_harness_command(&self, harness: ImpulseHarness) -> std::path::PathBuf {
        #[cfg(test)]
        if let Some(command) = &self.harness_command_override {
            return command.clone();
        }
        std::path::PathBuf::from(harness.command())
    }

    /// Check if the agent is enabled and ready.
    pub fn is_ready(&self) -> bool {
        match &self.config.mode {
            AgentMode::Api { .. } => self.inner.is_some(),
            AgentMode::Harness { harness } => {
                // Check if the CLI command exists
                which::which(self.resolve_harness_command(*harness)).is_ok()
            }
            AgentMode::Disabled => false,
        }
    }

    /// Get the agent's configuration.
    pub fn config(&self) -> &ImpulseAgentConfig {
        &self.config
    }

    /// Optional escalate model applied at construction.
    ///
    /// API mode reads the value copied onto the inner step context. Harness
    /// mode has no inner `Agent`, so the configured value is returned instead.
    pub fn escalate_model(&self) -> Option<&str> {
        self.inner
            .as_ref()
            .and_then(|agent| agent.step_context.escalate_model.as_deref())
            .or(self.config.escalate_model.as_deref())
    }

    /// Get recent recommendations.
    pub fn recommendations(&self) -> &[Recommendation] {
        &self.recommendations
    }

    /// Get latest pane summaries from the most recent coordination run.
    pub fn pane_summaries(&self) -> &[(String, Vec<String>)] {
        &self.pane_summaries
    }

    /// Get the current session history.
    pub fn session_history(&self) -> &[(String, String)] {
        &self.session_history
    }

    /// Build a context section from previous conversation turns.
    ///
    /// Returns an empty string when no history exists, so callers can
    /// cheaply skip prepending.
    fn build_history_context(&self) -> String {
        if self.session_history.is_empty() {
            return String::new();
        }
        let mut ctx = String::from("\n## Previous Context\n");
        for (prompt, response) in &self.session_history {
            ctx.push_str(&format!(
                "Q: {}\nA: {}\n\n",
                truncate(prompt, MAX_HISTORY_PROMPT_LEN),
                truncate(response, MAX_HISTORY_RESPONSE_LEN),
            ));
        }
        ctx
    }

    /// Record a turn in session history, evicting the oldest if over capacity.
    fn record_turn(&mut self, prompt: &str, response: &str) {
        self.session_history.push((
            truncate(prompt, MAX_HISTORY_PROMPT_LEN),
            truncate(response, MAX_HISTORY_RESPONSE_LEN),
        ));
        if self.session_history.len() > MAX_SESSION_HISTORY {
            let drain_count = self.session_history.len() - MAX_SESSION_HISTORY;
            self.session_history.drain(..drain_count);
        }
    }

    /// Clear session history for an explicit reset.
    pub fn clear_session(&mut self) {
        self.session_history.clear();
    }

    /// Return the number of turns currently stored in session history.
    pub fn session_turn_count(&self) -> usize {
        self.session_history.len()
    }

    /// Run local coordination checks (no LLM needed).
    pub fn coordinate_local(&mut self, insights: &[ExtractedInsight]) -> Vec<Recommendation> {
        let recs = coordinator::run_local_coordination(insights);
        self.recommendations.extend(recs.iter().cloned());
        // Keep only last 50 recommendations
        if self.recommendations.len() > 50 {
            let drain_count = self.recommendations.len() - 50;
            self.recommendations.drain(..drain_count);
        }
        recs
    }

    /// Run full coordination: recommendations (conflicts + errors + delegations)
    /// plus pane summaries. Stores both in the agent for later retrieval.
    pub fn coordinate_full(
        &mut self,
        insights: &[ExtractedInsight],
    ) -> coordinator::CoordinationResult {
        let result = coordinator::run_full_coordination(insights);
        self.recommendations
            .extend(result.recommendations.iter().cloned());
        // Keep only last 50 recommendations
        if self.recommendations.len() > 50 {
            let drain_count = self.recommendations.len() - 50;
            self.recommendations.drain(..drain_count);
        }
        self.pane_summaries = result.pane_summaries.clone();
        result
    }

    /// Request a code review via the LLM, enriched with cross-pane context.
    ///
    /// Uses `query_with_context()` so extracted insights are prepended to
    /// the user prompt as structured context. Wired to `AgentReviewCode` IPC.
    pub async fn review_code(
        &mut self,
        pane_name: &str,
        insights_text: &[String],
        extracted_insights: &[ExtractedInsight],
    ) -> AgentResult<String> {
        let user_msg = prompts::build_review_prompt(pane_name, insights_text);
        self.query_with_context(prompts::CODE_REVIEW_SYSTEM, &user_msg, extracted_insights)
            .await
    }

    /// Request error analysis via the LLM, enriched with cross-pane context.
    ///
    /// Uses `query_with_context()` so extracted insights are prepended to
    /// the user prompt as structured context. Wired to `AgentAnalyzeError` IPC.
    pub async fn analyze_error(
        &mut self,
        pane_name: &str,
        error_text: &str,
        extracted_insights: &[ExtractedInsight],
    ) -> AgentResult<String> {
        let user_msg = prompts::build_error_prompt(pane_name, error_text);
        self.query_with_context(
            prompts::ERROR_ANALYSIS_SYSTEM,
            &user_msg,
            extracted_insights,
        )
        .await
    }

    /// Request cross-pane coordination analysis via the LLM.
    ///
    /// Uses `query_with_context()` so extracted insights are prepended to
    /// the user prompt as structured context.
    pub async fn coordinate_llm(
        &mut self,
        pane_summaries: &[(String, Vec<String>)],
        extracted_insights: &[ExtractedInsight],
    ) -> AgentResult<String> {
        let user_msg = prompts::build_coordination_prompt(pane_summaries);
        self.query_with_context(prompts::COORDINATION_SYSTEM, &user_msg, extracted_insights)
            .await
    }

    /// Request a pane summary via the LLM, enriched with cross-pane context.
    ///
    /// Uses `query_with_context()` so extracted insights are prepended to
    /// the user prompt as structured context. Wired to `AgentSummarizePane` IPC.
    pub async fn summarize_pane(
        &mut self,
        pane_name: &str,
        raw_output: &str,
        extracted_insights: &[ExtractedInsight],
    ) -> AgentResult<String> {
        let user_msg = prompts::build_summary_prompt(pane_name, raw_output);
        self.query_with_context(prompts::SUMMARIZE_SYSTEM, &user_msg, extracted_insights)
            .await
    }

    /// Run a CLI harness command and return the output (plain string).
    ///
    /// This is the legacy entry point that passes a simple string prompt.
    /// Internally wraps the prompt in a [`harness::HarnessRequest`] and
    /// routes through the structured JSON protocol.
    pub async fn harness_query(&self, prompt: &str) -> AgentResult<String> {
        let resp = self.harness_query_structured("", prompt, &[], None).await?;
        Ok(resp.content)
    }

    /// Run a CLI harness command using the structured JSON protocol.
    ///
    /// **Protocol:**
    /// 1. Serialize a [`harness::HarnessRequest`] to a temp file with separated
    ///    `system_prompt`, `user_prompt`, `context`, and `max_tokens` fields.
    /// 2. Set `IMPULSE_HARNESS_REQUEST` env var pointing to that file.
    /// 3. Invoke `<harness> --print <combined_prompt>` where `combined_prompt`
    ///    is `system_prompt + "\n\n" + user_prompt` (backward-compat fallback).
    /// 4. Parse stdout as [`harness::HarnessResponse`] JSON if possible.
    /// 5. **Fallback:** treat raw stdout as plain text content.
    ///
    /// The `--print` argument carries a combined prompt so that harnesses that
    /// do not read `IMPULSE_HARNESS_REQUEST` still get the full context as a
    /// plain string. The structured request file carries the separated fields
    /// for protocol-aware harnesses.
    pub async fn harness_query_structured(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        context: &[ExtractedInsight],
        max_tokens: Option<u32>,
    ) -> AgentResult<harness::HarnessResponse> {
        self.harness_query_structured_with_timeout(
            system_prompt,
            user_prompt,
            context,
            max_tokens,
            DEFAULT_HARNESS_TIMEOUT,
        )
        .await
    }

    /// Test/DI seam for [`harness_query_structured`](Self::harness_query_structured):
    /// same behavior with an overridable timeout, so tests can prove the
    /// timeout path fires without waiting out the full production budget.
    /// Mirrors `llm_backends::Agent::chat_with_tools_capped_timeout`'s
    /// pattern (a private `_with_timeout`/`_timeout` seam behind the public,
    /// fixed-default entry point).
    async fn harness_query_structured_with_timeout(
        &self,
        system_prompt: &str,
        user_prompt: &str,
        context: &[ExtractedInsight],
        max_tokens: Option<u32>,
        timeout: Duration,
    ) -> AgentResult<harness::HarnessResponse> {
        let harness_kind = match &self.config.mode {
            AgentMode::Harness { harness } => *harness,
            _ => {
                return Err(AgentError::InvalidRequest(
                    "Agent not in harness mode".to_string(),
                ))
            }
        };

        // Build the structured request with separated fields
        let request = harness::HarnessRequest {
            system_prompt: system_prompt.to_string(),
            user_prompt: user_prompt.to_string(),
            context: context.to_vec(),
            max_tokens,
        };

        // Write request to temp file (persists until _request_file is dropped)
        let _request_file = harness::write_request_file(&request).map_err(|e| {
            AgentError::ApiRequest(format!("Failed to write harness request file: {e}"))
        })?;

        // Combine system + user prompt into a single positional argument so
        // harnesses that ignore IMPULSE_HARNESS_REQUEST still receive the full
        // context. The leading args (e.g. `--print`, `run`, `exec`) are
        // per-harness; the prompt is always the trailing positional.
        let print_arg = if system_prompt.is_empty() {
            user_prompt.to_string()
        } else {
            format!("{}\n\n{}", system_prompt, user_prompt)
        };

        let harness_command = self.resolve_harness_command(harness_kind);
        let harness_command_display = harness_command.display().to_string();
        let mut cmd = tokio::process::Command::new(&harness_command);
        cmd.args(harness_kind.invocation_args()).arg(&print_arg);
        // The capture below only reads handles that were piped;
        // inherited ones would send the reply to this process's own stdout
        // and leave `output.stdout` empty. Stdin is closed so a harness can
        // never sit waiting on it.
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        // Set env var pointing to the structured request file
        cmd.env(
            "IMPULSE_HARNESS_REQUEST",
            _request_file.path().to_string_lossy().as_ref(),
        );

        // If the timeout below fires, the `cmd.output()` future (and the
        // `Child` it owns) is dropped. Without `kill_on_drop`, that would
        // leave the harness CLI running as an orphaned process instead of
        // being killed -- the same bug class already fixed in
        // `tooling::builtin::bash_exec::BashExecTool::execute` and
        // `impulse_ion::pi_adapter`'s watchdog. `kill_on_drop(true)` makes a
        // dropped future send SIGKILL to the child instead.
        cmd.kill_on_drop(true);

        // `kill_on_drop`/SIGKILL only reaches the *direct* child. Harness
        // CLIs are typically native binaries (exec-replaced directly), but a
        // harness that's itself a wrapper script forks a grandchild (e.g.
        // `sh script.sh` running `sleep`/the real work as a child of `sh`,
        // rather than exec-replacing it the way `sh -c "cmd"` does for a
        // single simple command) -- SIGKILL-ing just `sh` leaves that
        // grandchild running, orphaned. Regression test found this exact gap
        // (`test_harness_query_kills_hung_child_instead_of_orphaning`).
        // Fixed the same way `impulse_ion::pi_adapter`'s watchdog already
        // does: put the child in its own process group at spawn
        // (`process_group(0)`, pgid == the child's own pid) so a timeout can
        // kill the whole group, not just the direct child.
        #[cfg(unix)]
        {
            // tokio::process::Command exposes `process_group` natively
            // (unlike `pi_adapter.rs`'s std::process::Command, which needs
            // the `std::os::unix::process::CommandExt` trait in scope).
            cmd.process_group(0);
        }

        // Previously this call had no timeout at all: a hung harness CLI
        // (network stall, waiting on stdin, an unattended auth prompt) meant
        // `.output().await` never returned. The daemon intentionally
        // admits only one logical turn on its cached agent so history cannot
        // fork (concurrent requests receive typed Busy); this timeout bounds
        // how long a wedged turn can retain that async guard before retries
        // may proceed. `tokio::time::timeout` returns a typed
        // `AgentError::HarnessTimedOut` instead of hanging indefinitely.
        let mut child = cmd.spawn().map_err(|e| {
            AgentError::ApiRequest(format!("Failed to spawn {harness_command_display}: {e}"))
        })?;
        // Unlike `kill_on_drop`, this guard targets the whole isolated group
        // synchronously from Drop, so external task cancellation is covered
        // as well as the explicit timeout branch below.
        let mut process_group_guard = crate::process_group::ProcessGroupGuard::new(child.id());

        let output = match tokio::time::timeout(
            timeout,
            crate::tooling::capture::wait_with_capped_output(
                &mut child,
                MAX_HARNESS_STDOUT_BYTES,
                MAX_HARNESS_STDERR_BYTES,
            ),
        )
        .await
        {
            Ok(result) => {
                let output = result.map_err(|e| {
                    AgentError::ApiRequest(format!(
                        "Failed to run {}: {}",
                        harness_command_display, e
                    ))
                })?;
                process_group_guard.disarm();
                output
            }
            Err(_elapsed) => {
                // Returning drops the still-armed process-group guard, then
                // the Child (`kill_on_drop`), killing wrapper grandchildren
                // before the caller observes the timeout.
                return Err(AgentError::HarnessTimedOut {
                    command: harness_command_display,
                    seconds: timeout.as_secs(),
                });
            }
        };

        if output.status.success() {
            if output.stdout.truncated() {
                return Err(AgentError::ApiResponse(format!(
                    "{harness_command_display} wrote {} bytes, more than the \
                     {MAX_HARNESS_STDOUT_BYTES}-byte reply limit",
                    output.stdout.total
                )));
            }
            let stdout = String::from_utf8_lossy(&output.stdout.bytes).to_string();
            Ok(harness::HarnessResponse::parse_or_plain(&stdout))
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr.bytes);
            Err(AgentError::ApiResponse(format!(
                "{} exited with {}: {}",
                harness_command_display, output.status, stderr
            )))
        }
    }

    /// Query the agent with additional context from the context lifecycle.
    ///
    /// In **harness mode**, the insights are passed both as structured data in
    /// the [`harness::HarnessRequest`] `context` field (for protocol-aware
    /// harnesses) *and* as a text block in the `--print` argument (for
    /// backward compatibility with plain-text harnesses).
    ///
    /// In **API mode**, builds a text context block from insights and prepends
    /// it to the user prompt.
    pub async fn query_with_context(
        &mut self,
        system_prompt: &str,
        user_prompt: &str,
        insights: &[ExtractedInsight],
    ) -> AgentResult<String> {
        self.query_with_context_remembering(system_prompt, user_prompt, insights, user_prompt)
            .await
    }

    /// [`Self::query_with_context`], recording `remembered` as the turn's
    /// question; see [`Self::query_remembering`].
    pub async fn query_with_context_remembering(
        &mut self,
        system_prompt: &str,
        user_prompt: &str,
        insights: &[ExtractedInsight],
        remembered: &str,
    ) -> AgentResult<String> {
        // Build text-enriched prompt (used for both API and --print fallback)
        let context_block = prompts::build_context_prompt(insights);
        let enriched_prompt = if context_block.is_empty() {
            user_prompt.to_string()
        } else {
            format!("{context_block}\n\n{user_prompt}")
        };

        match &self.config.mode {
            AgentMode::Harness { .. } => {
                // Prepend session history for conversational continuity
                let history_ctx = self.build_history_context();
                let final_prompt = if history_ctx.is_empty() {
                    enriched_prompt
                } else {
                    format!("{history_ctx}\n{enriched_prompt}")
                };

                // Pass structured insights + system prompt through the protocol
                let resp = self
                    .harness_query_structured(
                        system_prompt,
                        &final_prompt,
                        insights,
                        Some(self.config.max_tokens),
                    )
                    .await?;

                self.record_turn(remembered, &resp.content);
                Ok(resp.content)
            }
            _ => {
                // API and Disabled modes: text-only enrichment, remembering
                // the question as the harness path above does.
                self.query_remembering(system_prompt, &enriched_prompt, remembered)
                    .await
            }
        }
    }

    /// Generic query: routes to API or harness depending on mode.
    ///
    /// Automatically prepends session history context and records
    /// the (prompt, response) turn for future queries.
    ///
    /// In harness mode, passes the system prompt as a structured field in the
    /// [`harness::HarnessRequest`] and as a combined `--print` argument for
    /// backward compatibility.
    pub async fn query(&mut self, system_prompt: &str, user_prompt: &str) -> AgentResult<String> {
        self.query_remembering(system_prompt, user_prompt, user_prompt)
            .await
    }

    /// [`Self::query`], recording `remembered` as the turn's question in the
    /// session history instead of the whole prompt. Callers that wrap the
    /// operator's question in context (a permission preamble, a workspace
    /// snapshot, extracted insights) pass the bare question: the history
    /// keeps only the first `MAX_HISTORY_PROMPT_LEN` bytes of what it
    /// records, so recording the wrapped prompt kept the wrapping and lost
    /// the question, and a follow-up turn never saw it.
    pub async fn query_remembering(
        &mut self,
        system_prompt: &str,
        user_prompt: &str,
        remembered: &str,
    ) -> AgentResult<String> {
        // Prepend session history so the LLM has conversational continuity
        let history_ctx = self.build_history_context();
        let enriched_prompt = if history_ctx.is_empty() {
            user_prompt.to_string()
        } else {
            format!("{history_ctx}\n{user_prompt}")
        };

        let result = match &self.config.mode {
            AgentMode::Api { .. } => {
                let agent = self.inner.as_mut().ok_or_else(|| {
                    AgentError::InvalidRequest("Agent not initialized".to_string())
                })?;
                agent.system_prompt = Some(system_prompt.to_string());
                // Continuity comes from the bounded summary prepended above
                // (`MAX_SESSION_HISTORY` turns). The inner agent's own history
                // also re-sent every past turn in full: the daemon caches one
                // agent for its whole life, so each request grew and the
                // context was carried twice until requests hit the model's
                // limit. Harness mode is already stateless per query.
                agent.clear_history();
                agent.chat(&enriched_prompt).await
            }
            AgentMode::Harness { .. } => {
                // Route through structured protocol with system prompt separated
                let resp = self
                    .harness_query_structured(
                        system_prompt,
                        &enriched_prompt,
                        &[],
                        Some(self.config.max_tokens),
                    )
                    .await?;
                Ok(resp.content)
            }
            AgentMode::Disabled => Err(AgentError::InvalidRequest("Agent is disabled".to_string())),
        };

        // On success, record the turn: the caller's question, not the
        // history-enriched prompt.
        if let Ok(ref response) = result {
            self.record_turn(remembered, response);
        }

        result
    }

    /// Run one history-free, tool-free turn for a revision-bound control-plane
    /// decision. Governed Supervisor reviews must not inherit unrelated chat
    /// history from another task or write their response back into that shared
    /// conversation.
    pub async fn query_stateless(
        &mut self,
        system_prompt: &str,
        user_prompt: &str,
    ) -> AgentResult<String> {
        match &self.config.mode {
            AgentMode::Api { .. } => {
                let agent = self.inner.as_ref().ok_or_else(|| {
                    AgentError::InvalidRequest("Agent not initialized".to_string())
                })?;
                let mut ctx = agent.step_context.clone();
                ctx.actor = impulse_ops::governed_task::GovernedActorKind::Supervisor;
                ctx.current_model = agent.model.clone();
                ctx.tool_round = 0;
                let actor_id = match &self.config.mode {
                    AgentMode::Api { provider, .. } => {
                        Some(governed_api_actor_id(*provider, &agent.model))
                    }
                    _ => None,
                };
                let request = crate::llm_backends::ChatRequest {
                    model: crate::agent::step_model::resolve_step_model(
                        &ctx,
                        &agent.model,
                        actor_id.as_deref(),
                    ),
                    messages: vec![
                        crate::llm_backends::Message::text(
                            crate::llm_backends::Role::System,
                            system_prompt,
                        ),
                        crate::llm_backends::Message::text(
                            crate::llm_backends::Role::User,
                            user_prompt,
                        ),
                    ],
                    temperature: 0.0,
                    max_tokens: Some(self.config.max_tokens),
                    tools: Vec::new(),
                };
                agent
                    .provider
                    .chat(request)
                    .await
                    .map(|response| response.content)
            }
            AgentMode::Harness { .. } => Err(AgentError::InvalidRequest(
                "governed stateless review requires an API runtime with an empty tool set; generic coding harnesses are not structurally read-only"
                    .to_string(),
            )),
            AgentMode::Disabled => Err(AgentError::InvalidRequest("Agent is disabled".to_string())),
        }
    }

    /// Clear conversation history (API mode) and session history.
    pub fn clear_history(&mut self) {
        if let Some(agent) = &mut self.inner {
            agent.clear_history();
        }
        self.session_history.clear();
    }

    /// Get a status summary of the agent.
    pub fn status_summary(&self) -> String {
        match &self.config.mode {
            AgentMode::Api { provider, model } => {
                let default = provider.default_model();
                let model_name = model.as_deref().unwrap_or(&default);
                let ready = if self.is_ready() {
                    "ready"
                } else {
                    "no API key"
                };
                format!("API ({}, {}) [{}]", provider.as_str(), model_name, ready)
            }
            AgentMode::Harness { harness } => {
                let ready = if self.is_ready() {
                    "available"
                } else {
                    "not found"
                };
                format!("Harness ({}) [{}]", harness.as_str(), ready)
            }
            AgentMode::Disabled => "Disabled".to_string(),
        }
    }

    /// Non-secret execution provenance for a daemon-owned governed review.
    /// The actor kind still expresses the Supervisor role; this identifier
    /// records the API provider and resolved model used for the judgment.
    pub(crate) fn governed_review_actor(&self) -> impulse_ops::governed_task::GovernedActor {
        let id = match &self.config.mode {
            AgentMode::Api { provider, model } => {
                // `ImpulseAgent::new` resolves a missing configured model into
                // `Agent::model` before any request is sent. Provenance must
                // use that exact request model rather than mislabeling a
                // defaulted turn with the provider name.
                let resolved_model = self
                    .inner
                    .as_ref()
                    .map(|agent| agent.model.as_str())
                    .or(model.as_deref())
                    .unwrap_or("model-unavailable");
                governed_api_actor_id(*provider, resolved_model)
            }
            AgentMode::Harness { harness } => {
                format!("impulse-agent:harness:{}", harness.as_str())
            }
            AgentMode::Disabled => "impulse-agent:disabled".to_string(),
        };
        impulse_ops::governed_task::GovernedActor {
            kind: impulse_ops::governed_task::GovernedActorKind::Supervisor,
            id,
        }
    }
}

/// Resolve an ImpulseAgent from state config values.
/// Returns None if the agent is disabled or cannot be created.
pub fn resolve_from_config(
    provider_str: Option<&str>,
    api_key: Option<&str>,
    model: Option<&str>,
    harness_str: Option<&str>,
    escalate_model: Option<&str>,
) -> Option<ImpulseAgent> {
    // Harness takes priority if specified
    if let Some(h) = harness_str.and_then(ImpulseHarness::parse) {
        let mut config = ImpulseAgentConfig::harness(h);
        if let Some(escalate) = escalate_model {
            config = config.with_escalate_model(escalate);
        }
        return match ImpulseAgent::new(config) {
            Ok(agent) => Some(agent),
            Err(err) => {
                tracing::error!(
                    "failed to create harness agent for harness '{}': {}",
                    h.as_str(),
                    err
                );
                None
            }
        };
    }

    // Then try API mode
    if let Some(p) = provider_str.and_then(ImpulseProvider::parse) {
        let mut config = ImpulseAgentConfig::api(p);
        if let Some(key) = api_key {
            config = config.with_api_key(key);
        }
        if let Some(m) = model {
            config = config.with_model(m);
        }
        if let Some(escalate) = escalate_model {
            config = config.with_escalate_model(escalate);
        }
        return match ImpulseAgent::new(config) {
            Ok(agent) => Some(agent),
            Err(err) => {
                tracing::error!(
                    "failed to create API agent for provider '{}': {}",
                    p.as_str(),
                    err
                );
                None
            }
        };
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn governed_api_actor_identity_binds_the_exact_model() {
        let slash_and_dot = governed_api_actor_id(ImpulseProvider::Anthropic, "org/model.v1");
        let hyphenated = governed_api_actor_id(ImpulseProvider::Anthropic, "org-model-v1");

        assert_ne!(slash_and_dot, hyphenated);
        assert!(slash_and_dot.starts_with("impulse-agent:api:anthropic:org-model-v1:sha256-"));
        assert!(hyphenated.starts_with("impulse-agent:api:anthropic:org-model-v1:sha256-"));
        assert_eq!(slash_and_dot.rsplit('-').next().unwrap().len(), 64);
        assert_eq!(hyphenated.rsplit('-').next().unwrap().len(), 64);
    }

    #[test]
    fn test_impulse_provider_parse() {
        assert_eq!(
            ImpulseProvider::parse("anthropic"),
            Some(ImpulseProvider::Anthropic)
        );
        assert_eq!(
            ImpulseProvider::parse("claude"),
            Some(ImpulseProvider::Anthropic)
        );
        assert_eq!(
            ImpulseProvider::parse("openai"),
            Some(ImpulseProvider::OpenAi)
        );
        assert_eq!(ImpulseProvider::parse("gpt"), Some(ImpulseProvider::OpenAi));
        assert_eq!(
            ImpulseProvider::parse("minimax"),
            Some(ImpulseProvider::Minimax)
        );
        assert_eq!(ImpulseProvider::parse("invalid"), None);
    }

    #[test]
    fn test_impulse_harness_parse() {
        assert_eq!(
            ImpulseHarness::parse("claude-code"),
            Some(ImpulseHarness::ClaudeCode)
        );
        assert_eq!(
            ImpulseHarness::parse("claude"),
            Some(ImpulseHarness::ClaudeCode)
        );
        assert_eq!(
            ImpulseHarness::parse("opencode"),
            Some(ImpulseHarness::OpenCode)
        );
        assert_eq!(ImpulseHarness::parse("codex"), Some(ImpulseHarness::Codex));
        assert_eq!(
            ImpulseHarness::parse("gemini"),
            Some(ImpulseHarness::Gemini)
        );
        assert_eq!(
            ImpulseHarness::parse("antigravity"),
            Some(ImpulseHarness::Gemini)
        );
        assert_eq!(ImpulseHarness::parse("invalid"), None);
    }

    #[test]
    fn test_impulse_harness_invocation_args() {
        // Each harness has its own non-interactive entry point; the prompt is
        // appended as the trailing positional by the caller.
        assert_eq!(ImpulseHarness::ClaudeCode.invocation_args(), &["--print"]);
        assert_eq!(ImpulseHarness::OpenCode.invocation_args(), &["run"]);
        assert_eq!(ImpulseHarness::Codex.invocation_args(), &["exec"]);
        assert_eq!(ImpulseHarness::Gemini.invocation_args(), &["-p"]);
        // command() returns the binary name for `which` lookups.
        assert_eq!(ImpulseHarness::Codex.command(), "codex");
        assert_eq!(ImpulseHarness::Codex.as_str(), "codex");
        assert_eq!(ImpulseHarness::Gemini.command(), "gemini");
        assert_eq!(ImpulseHarness::Gemini.as_str(), "gemini");
    }

    #[test]
    fn test_agent_mode_default_is_disabled() {
        let mode = AgentMode::default();
        assert_eq!(mode, AgentMode::Disabled);
    }

    #[test]
    fn test_config_api() {
        let config = ImpulseAgentConfig::api(ImpulseProvider::Anthropic)
            .with_api_key("test-key")
            .with_model("claude-opus-4-5-20250514");
        assert!(config.is_enabled());
        match &config.mode {
            AgentMode::Api { provider, model } => {
                assert_eq!(*provider, ImpulseProvider::Anthropic);
                assert_eq!(model.as_deref(), Some("claude-opus-4-5-20250514"));
            }
            _ => panic!("Expected API mode"),
        }
    }

    #[test]
    fn test_config_harness() {
        let config = ImpulseAgentConfig::harness(ImpulseHarness::ClaudeCode);
        assert!(config.is_enabled());
        match &config.mode {
            AgentMode::Harness { harness } => {
                assert_eq!(*harness, ImpulseHarness::ClaudeCode);
            }
            _ => panic!("Expected Harness mode"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn governed_stateless_review_rejects_generic_harness_before_spawn() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::TempDir::new().unwrap();
        let sentinel = temp.path().join("harness-spawned");
        let harness = temp.path().join("fake-harness.sh");
        std::fs::write(
            &harness,
            format!(
                "#!/bin/sh\nprintf spawned > '{}'\nprintf '{{}}'\n",
                sentinel.display()
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&harness).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&harness, permissions).unwrap();

        let mut agent = ImpulseAgent::new(ImpulseAgentConfig::harness(ImpulseHarness::ClaudeCode))
            .unwrap()
            .with_test_harness_command(harness);
        let error = agent
            .query_stateless("read-only", "review")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not structurally read-only"));
        assert!(!sentinel.exists(), "generic harness must not be spawned");
    }

    struct RecordingStatelessProvider {
        models: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    /// Records how many messages each request carried.
    struct MessageCountProvider {
        counts: std::sync::Arc<std::sync::Mutex<Vec<usize>>>,
    }

    #[async_trait::async_trait]
    impl LlmProvider for MessageCountProvider {
        fn name(&self) -> &str {
            "message-count"
        }
        fn default_model(&self) -> &str {
            "count-default"
        }
        async fn chat(
            &self,
            request: crate::llm_backends::ChatRequest,
        ) -> AgentResult<crate::llm_backends::ChatResponse> {
            self.counts.lock().unwrap().push(request.messages.len());
            Ok(crate::llm_backends::ChatResponse {
                content: "ok".to_string(),
                model: request.model,
                usage: crate::llm_backends::Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                    ..Default::default()
                },
                stop_reason: crate::llm_backends::StopReason::EndTurn,
                tool_calls: Vec::new(),
            })
        }
        fn supported_models(&self) -> Vec<&str> {
            vec!["count-default"]
        }
    }

    /// Review P2: the cached API agent re-sent every past turn on each
    /// query, so requests grew by two messages per turn without bound.
    struct ContentRecordingProvider {
        requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl LlmProvider for ContentRecordingProvider {
        fn name(&self) -> &str {
            "content-recording"
        }
        fn default_model(&self) -> &str {
            "content-default"
        }
        async fn chat(
            &self,
            request: crate::llm_backends::ChatRequest,
        ) -> AgentResult<crate::llm_backends::ChatResponse> {
            let text = request
                .messages
                .iter()
                .map(|message| message.content.clone())
                .collect::<Vec<_>>()
                .join("\n");
            self.requests.lock().unwrap().push(text);
            Ok(crate::llm_backends::ChatResponse {
                content: "answer".to_string(),
                model: request.model,
                usage: crate::llm_backends::Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                    ..Default::default()
                },
                stop_reason: crate::llm_backends::StopReason::EndTurn,
                tool_calls: Vec::new(),
            })
        }
        fn supported_models(&self) -> Vec<&str> {
            vec!["content-default"]
        }
    }

    /// Refutation review of 3b8768e: the history kept the first 200 bytes
    /// of a wrapped prompt (SupervisorChat's permission preamble), so the
    /// next turn never saw the operator's previous question.
    #[tokio::test]
    async fn test_a_follow_up_turn_sees_the_previous_question_not_its_wrapping() {
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut agent = ImpulseAgent::with_test_provider(Box::new(ContentRecordingProvider {
            requests: std::sync::Arc::clone(&requests),
        }));
        let wrapped = format!(
            "Supervisor permission state:\n{}\n\nOperator request:\nFIRST-QUESTION-MARKER",
            "x".repeat(500)
        );
        agent
            .query_remembering("system", &wrapped, "FIRST-QUESTION-MARKER")
            .await
            .expect("first turn");
        agent
            .query("system", "a follow-up")
            .await
            .expect("second turn");

        let requests = requests.lock().unwrap();
        assert!(
            requests[1].contains("FIRST-QUESTION-MARKER"),
            "the follow-up must carry the previous question: {}",
            requests[1]
        );
    }

    /// Verification round on 88fef92: AgentAssist with a context string
    /// still remembered the wrapper ("Context:"), not the request.
    #[tokio::test]
    async fn test_a_follow_up_after_query_with_context_sees_the_request() {
        let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut agent = ImpulseAgent::with_test_provider(Box::new(ContentRecordingProvider {
            requests: std::sync::Arc::clone(&requests),
        }));
        let wrapped = format!("Context:\n{}\n\nRequest:\nREQUEST-MARKER", "x".repeat(500));
        agent
            .query_with_context_remembering("system", &wrapped, &[], "REQUEST-MARKER")
            .await
            .expect("first turn");
        agent
            .query("system", "a follow-up")
            .await
            .expect("second turn");
        assert!(requests.lock().unwrap()[1].contains("REQUEST-MARKER"));
    }

    #[tokio::test]
    async fn test_api_query_request_size_stays_bounded() {
        let counts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut agent = ImpulseAgent::with_test_provider(Box::new(MessageCountProvider {
            counts: std::sync::Arc::clone(&counts),
        }));
        for turn in 0..12 {
            agent
                .query("system", &format!("question {turn}"))
                .await
                .expect("query");
        }
        let counts = counts.lock().unwrap();
        assert_eq!(counts.len(), 12);
        assert!(
            counts.iter().all(|&count| count == counts[0]),
            "every request must carry the same number of messages: {counts:?}"
        );
    }

    #[async_trait::async_trait]
    impl LlmProvider for RecordingStatelessProvider {
        fn name(&self) -> &str {
            "recording-stateless"
        }
        fn default_model(&self) -> &str {
            "stateless-default"
        }
        async fn chat(
            &self,
            request: crate::llm_backends::ChatRequest,
        ) -> AgentResult<crate::llm_backends::ChatResponse> {
            self.models.lock().unwrap().push(request.model.clone());
            Ok(crate::llm_backends::ChatResponse {
                content: "reviewed".to_string(),
                model: request.model,
                usage: crate::llm_backends::Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                    ..Default::default()
                },
                stop_reason: crate::llm_backends::StopReason::EndTurn,
                tool_calls: Vec::new(),
            })
        }
        fn supported_models(&self) -> Vec<&str> {
            vec!["stateless-default"]
        }
    }

    #[tokio::test]
    async fn test_query_stateless_calls_decide_step_model_identity() {
        let models = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut agent = ImpulseAgent::with_test_provider(Box::new(RecordingStatelessProvider {
            models: std::sync::Arc::clone(&models),
        }));
        let reply = agent
            .query_stateless("read-only", "review")
            .await
            .expect("stateless review should succeed");
        assert_eq!(reply, "reviewed");
        assert_eq!(models.lock().unwrap().as_slice(), ["stateless-default"]);
    }

    #[tokio::test]
    async fn test_query_stateless_after_verifier_failure_sends_escalate_model() {
        use impulse_ops::governed_task::GovernedVerificationOutcome;

        let models = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut agent = ImpulseAgent::with_test_provider(Box::new(RecordingStatelessProvider {
            models: std::sync::Arc::clone(&models),
        }));
        if let Some(inner) = agent.inner_agent_mut() {
            inner.step_context.latest_verification = Some(GovernedVerificationOutcome::Failed);
            inner.step_context.escalate_model = Some("escalate-model".to_string());
        }
        agent
            .query_stateless("read-only", "review")
            .await
            .expect("stateless review should succeed");
        assert_eq!(models.lock().unwrap().as_slice(), ["escalate-model"]);
    }

    #[test]
    fn test_config_disabled() {
        let config = ImpulseAgentConfig::default();
        assert!(!config.is_enabled());
    }

    #[test]
    fn test_agent_new_disabled() {
        let config = ImpulseAgentConfig::default();
        let agent = ImpulseAgent::new(config).unwrap();
        assert!(!agent.is_ready());
        assert_eq!(agent.status_summary(), "Disabled");
    }

    #[test]
    fn test_agent_new_api_no_key() {
        // Without env var set, should fail
        std::env::remove_var("ANTHROPIC_API_KEY");
        std::env::remove_var("CLAUDE_API_KEY");
        let config = ImpulseAgentConfig::api(ImpulseProvider::Anthropic);
        let result = ImpulseAgent::new(config);
        assert!(result.is_err());
    }

    #[test]
    fn test_agent_new_api_with_key() {
        let config =
            ImpulseAgentConfig::api(ImpulseProvider::Anthropic).with_api_key("test-key-123");
        let agent = ImpulseAgent::new(config).unwrap();
        assert!(agent.is_ready());
        assert!(agent.status_summary().contains("anthropic"));
        assert!(agent.status_summary().contains("ready"));
    }

    #[test]
    fn test_agent_local_coordination() {
        let config = ImpulseAgentConfig::api(ImpulseProvider::Anthropic).with_api_key("test-key");
        let mut agent = ImpulseAgent::new(config).unwrap();

        let insights = vec![
            ExtractedInsight {
                pane_id: 1,
                agent_kind: crate::context_lifecycle::types::AgentKind::ClaudeCode,
                timestamp: chrono::Utc::now(),
                insight_type: crate::context_lifecycle::types::InsightType::FileModified,
                content: "src/main.rs".to_string(),
                intent: None,
            },
            ExtractedInsight {
                pane_id: 2,
                agent_kind: crate::context_lifecycle::types::AgentKind::OpenCode,
                timestamp: chrono::Utc::now(),
                insight_type: crate::context_lifecycle::types::InsightType::FileModified,
                content: "src/main.rs".to_string(),
                intent: None,
            },
        ];

        let recs = agent.coordinate_local(&insights);
        assert_eq!(recs.len(), 1);
        assert_eq!(
            recs[0].recommendation_type,
            coordinator::RecommendationType::FileConflict
        );
    }

    #[test]
    fn test_resolve_from_config_disabled() {
        let agent = resolve_from_config(None, None, None, None, None);
        assert!(agent.is_none());
    }

    #[test]
    fn test_resolve_from_config_harness() {
        let agent = resolve_from_config(None, None, None, Some("claude-code"), None);
        assert!(agent.is_some());
    }

    #[test]
    fn test_resolve_from_config_api() {
        let agent = resolve_from_config(Some("anthropic"), Some("test-key"), None, None, None);
        assert!(agent.is_some());
        let agent = agent.unwrap();
        assert!(agent.is_ready());
    }

    #[test]
    fn test_resolve_from_config_applies_escalate_model() {
        let agent = resolve_from_config(
            Some("anthropic"),
            Some("test-key"),
            Some("haiku"),
            None,
            Some("claude-opus-4-6"),
        )
        .expect("API agent should resolve");
        assert_eq!(agent.escalate_model(), Some("claude-opus-4-6"));
        assert_eq!(
            agent.config().escalate_model.as_deref(),
            Some("claude-opus-4-6")
        );
    }

    #[test]
    fn test_resolve_from_config_blank_escalate_model_is_none() {
        let agent = resolve_from_config(
            Some("anthropic"),
            Some("test-key"),
            Some("haiku"),
            None,
            Some("   "),
        )
        .expect("API agent should resolve");
        assert!(agent.escalate_model().is_none());
    }

    #[test]
    fn test_resolve_from_config_harness_keeps_escalate_model() {
        let agent = resolve_from_config(
            None,
            None,
            None,
            Some("claude-code"),
            Some("claude-opus-4-6"),
        )
        .expect("harness agent should resolve");
        assert_eq!(agent.escalate_model(), Some("claude-opus-4-6"));
    }

    #[test]
    fn test_impulse_agent_new_applies_escalate_model_to_step_context() {
        let config = ImpulseAgentConfig::api(ImpulseProvider::Anthropic)
            .with_api_key("test-key")
            .with_escalate_model("claude-opus-4-6");
        let agent = ImpulseAgent::new(config).expect("API agent should construct");
        assert_eq!(agent.escalate_model(), Some("claude-opus-4-6"));
        let inner = agent.inner.as_ref().expect("API mode has an inner agent");
        assert_eq!(
            inner.step_context.escalate_model.as_deref(),
            Some("claude-opus-4-6")
        );
    }

    #[test]
    fn round_trip_impulse_agent_config_includes_escalate_model() {
        let original = ImpulseAgentConfig::api(ImpulseProvider::Anthropic)
            .with_api_key("test-key")
            .with_model("haiku")
            .with_escalate_model("opus");
        let json = serde_json::to_string(&original).unwrap();
        let recovered: ImpulseAgentConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(original.mode, recovered.mode);
        assert_eq!(original.escalate_model, recovered.escalate_model);
        assert!(
            !json.contains("test-key"),
            "API key must stay skip_serializing"
        );
    }

    #[test]
    fn test_provider_default_model() {
        // With env override — all providers return the override value.
        std::env::set_var("IMPULSE_MODEL", "custom-model");
        assert_eq!(ImpulseProvider::Anthropic.default_model(), "custom-model");
        assert_eq!(ImpulseProvider::OpenAi.default_model(), "custom-model");
        assert_eq!(ImpulseProvider::Minimax.default_model(), "custom-model");

        // Without env override — compiled defaults.
        std::env::remove_var("IMPULSE_MODEL");
        assert_eq!(
            ImpulseProvider::Anthropic.default_model(),
            "claude-sonnet-4-6"
        );
        assert_eq!(ImpulseProvider::OpenAi.default_model(), "gpt-4o");
        assert_eq!(ImpulseProvider::Minimax.default_model(), "abab6.5s-chat");
    }

    #[test]
    fn test_harness_command() {
        assert_eq!(ImpulseHarness::ClaudeCode.command(), "claude");
        assert_eq!(ImpulseHarness::OpenCode.command(), "opencode");
    }

    #[tokio::test]
    async fn test_query_with_context_disabled_agent_returns_error() {
        let config = ImpulseAgentConfig::default(); // Disabled
        let mut agent = ImpulseAgent::new(config).unwrap();

        let insights = vec![ExtractedInsight {
            pane_id: 1,
            agent_kind: crate::context_lifecycle::types::AgentKind::ClaudeCode,
            timestamp: chrono::Utc::now(),
            insight_type: crate::context_lifecycle::types::InsightType::FileModified,
            content: "src/main.rs".to_string(),
            intent: None,
        }];

        let result = agent
            .query_with_context("system", "user prompt", &insights)
            .await;
        assert!(result.is_err(), "disabled agent should return error");
    }

    #[tokio::test]
    async fn test_query_with_context_empty_insights_delegates_to_query() {
        // With empty insights, query_with_context should behave identically to query.
        // A disabled agent returns an error either way.
        let config = ImpulseAgentConfig::default();
        let mut agent = ImpulseAgent::new(config).unwrap();

        let result = agent.query_with_context("system", "user prompt", &[]).await;
        assert!(result.is_err());
    }

    #[test]
    fn test_agent_coordinate_full_stores_pane_summaries() {
        let config = ImpulseAgentConfig::api(ImpulseProvider::Anthropic).with_api_key("test-key");
        let mut agent = ImpulseAgent::new(config).unwrap();

        assert!(
            agent.pane_summaries().is_empty(),
            "should start with no summaries"
        );

        let now = chrono::Utc::now();
        let insights = vec![
            ExtractedInsight {
                pane_id: 1,
                agent_kind: crate::context_lifecycle::types::AgentKind::ClaudeCode,
                timestamp: now,
                insight_type: crate::context_lifecycle::types::InsightType::FileModified,
                content: "src/main.rs".to_string(),
                intent: None,
            },
            ExtractedInsight {
                pane_id: 2,
                agent_kind: crate::context_lifecycle::types::AgentKind::OpenCode,
                timestamp: now,
                insight_type: crate::context_lifecycle::types::InsightType::FileModified,
                content: "src/main.rs".to_string(),
                intent: None,
            },
            ExtractedInsight {
                pane_id: 2,
                agent_kind: crate::context_lifecycle::types::AgentKind::OpenCode,
                timestamp: now,
                insight_type: crate::context_lifecycle::types::InsightType::ErrorEncountered,
                content: "build error".to_string(),
                intent: None,
            },
        ];

        let result = agent.coordinate_full(&insights);

        // Result should contain both recommendations and pane summaries
        assert!(
            !result.recommendations.is_empty(),
            "should have recommendations"
        );
        assert_eq!(
            result.pane_summaries.len(),
            2,
            "should have 2 pane summaries"
        );

        // Agent should store the summaries for later retrieval
        assert_eq!(agent.pane_summaries().len(), 2);
        assert_eq!(agent.pane_summaries()[0].0, "pane-1");
        assert_eq!(agent.pane_summaries()[1].0, "pane-2");

        // Agent should also accumulate recommendations
        assert!(!agent.recommendations().is_empty());
    }

    // ── Session history tests ────────────────────────────────────────

    #[test]
    fn test_session_history_grows_with_record_turn() {
        let config = ImpulseAgentConfig::api(ImpulseProvider::Anthropic).with_api_key("test-key");
        let mut agent = ImpulseAgent::new(config).unwrap();

        assert_eq!(agent.session_turn_count(), 0);
        assert!(agent.session_history().is_empty());

        agent.record_turn("prompt 1", "response 1");
        assert_eq!(agent.session_turn_count(), 1);

        agent.record_turn("prompt 2", "response 2");
        assert_eq!(agent.session_turn_count(), 2);

        // Verify stored content
        assert_eq!(agent.session_history()[0].0, "prompt 1");
        assert_eq!(agent.session_history()[1].1, "response 2");
    }

    #[test]
    fn test_session_history_bounded_to_max() {
        let config = ImpulseAgentConfig::api(ImpulseProvider::Anthropic).with_api_key("test-key");
        let mut agent = ImpulseAgent::new(config).unwrap();

        // Push MAX_SESSION_HISTORY + 2 turns
        for i in 0..(MAX_SESSION_HISTORY + 2) {
            agent.record_turn(&format!("prompt {i}"), &format!("response {i}"));
        }

        assert_eq!(
            agent.session_turn_count(),
            MAX_SESSION_HISTORY,
            "history should be capped at MAX_SESSION_HISTORY"
        );

        // Oldest entries should have been evicted
        let first = &agent.session_history()[0];
        assert_eq!(first.0, "prompt 2", "oldest entries should be evicted");
    }

    #[test]
    fn test_clear_session_empties_history() {
        let config = ImpulseAgentConfig::api(ImpulseProvider::Anthropic).with_api_key("test-key");
        let mut agent = ImpulseAgent::new(config).unwrap();

        agent.record_turn("a", "b");
        agent.record_turn("c", "d");
        assert_eq!(agent.session_turn_count(), 2);

        agent.clear_session();
        assert_eq!(agent.session_turn_count(), 0);
        assert!(agent.session_history().is_empty());
    }

    #[test]
    fn test_build_history_context_empty_when_no_history() {
        let config = ImpulseAgentConfig::api(ImpulseProvider::Anthropic).with_api_key("test-key");
        let agent = ImpulseAgent::new(config).unwrap();

        assert!(
            agent.build_history_context().is_empty(),
            "no history should produce empty context"
        );
    }

    #[test]
    fn test_build_history_context_contains_previous_context_header() {
        let config = ImpulseAgentConfig::api(ImpulseProvider::Anthropic).with_api_key("test-key");
        let mut agent = ImpulseAgent::new(config).unwrap();

        agent.record_turn("what files changed?", "src/main.rs was modified");
        let ctx = agent.build_history_context();

        assert!(
            ctx.contains("## Previous Context"),
            "context should include 'Previous Context' header"
        );
        assert!(
            ctx.contains("Q: what files changed?"),
            "context should include the prompt"
        );
        assert!(
            ctx.contains("A: src/main.rs was modified"),
            "context should include the response"
        );
    }

    #[test]
    fn test_session_history_truncates_long_entries() {
        let config = ImpulseAgentConfig::api(ImpulseProvider::Anthropic).with_api_key("test-key");
        let mut agent = ImpulseAgent::new(config).unwrap();

        let long_prompt = "x".repeat(MAX_HISTORY_PROMPT_LEN + 100);
        let long_response = "y".repeat(MAX_HISTORY_RESPONSE_LEN + 100);

        agent.record_turn(&long_prompt, &long_response);

        let (stored_prompt, stored_response) = &agent.session_history()[0];
        // Truncated entries end with "..." and are shorter than the original
        assert!(
            stored_prompt.len() <= MAX_HISTORY_PROMPT_LEN + 3,
            "prompt should be truncated"
        );
        assert!(
            stored_prompt.ends_with("..."),
            "truncated prompt should end with ellipsis"
        );
        assert!(
            stored_response.len() <= MAX_HISTORY_RESPONSE_LEN + 3,
            "response should be truncated"
        );
        assert!(
            stored_response.ends_with("..."),
            "truncated response should end with ellipsis"
        );
    }

    #[test]
    fn test_truncate_respects_char_boundaries() {
        // Multibyte char: each e-acute is 2 bytes
        let s = "\u{00e9}".repeat(150); // 300 bytes, 150 chars
        let result = truncate(&s, 100);
        // Should not panic and should be valid UTF-8
        assert!(result.len() <= 103 + 3); // worst case: 100 bytes + "..."
        assert!(result.ends_with("..."));
    }

    #[test]
    fn test_session_turn_count_reflects_state() {
        let config = ImpulseAgentConfig::api(ImpulseProvider::Anthropic).with_api_key("test-key");
        let mut agent = ImpulseAgent::new(config).unwrap();

        assert_eq!(agent.session_turn_count(), 0);
        agent.record_turn("q1", "a1");
        assert_eq!(agent.session_turn_count(), 1);
        agent.record_turn("q2", "a2");
        assert_eq!(agent.session_turn_count(), 2);
        agent.clear_session();
        assert_eq!(agent.session_turn_count(), 0);
    }

    // ── Harness subprocess timeout / kill_on_drop regression tests
    //    (same-day Opus sweep: `harness_query_structured`'s `.output().await`
    //    previously had no timeout and no `kill_on_drop`) ──────────────────

    /// Recorded review item: harness output was collected with
    /// `wait_with_output`, which keeps everything the CLI writes.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_harness_reply_over_the_cap_is_refused_not_kept() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let harness = dir.path().join("claude");
        std::fs::write(
            &harness,
            format!(
                "#!/bin/sh\nhead -c {} /dev/zero\n",
                MAX_HARNESS_STDOUT_BYTES + 1
            ),
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&harness).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&harness, permissions).unwrap();
        let agent = ImpulseAgent::new(ImpulseAgentConfig::harness(ImpulseHarness::ClaudeCode))
            .unwrap()
            .with_test_harness_command(harness);
        let error = agent
            .harness_query_structured_with_timeout(
                "system",
                "hello",
                &[],
                None,
                Duration::from_secs(60),
            )
            .await
            .expect_err("a reply over the cap is refused");
        assert!(error.to_string().contains("reply limit"), "{error}");
    }

    /// Writes an executable shell script into a fresh temp directory that
    /// just sleeps, standing in for a hung harness CLI
    /// without depending on a real `claude`/`codex`/`gemini` binary being
    /// installed on the test machine.
    fn write_hanging_fake_harness_binary() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let script_path = dir.path().join("claude");
        std::fs::write(&script_path, "#!/bin/sh\nsleep 30\n").expect("write fake harness script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script_path)
                .expect("stat fake harness script")
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script_path, perms).expect("chmod fake harness script");
        }
        (dir, script_path)
    }

    #[tokio::test]
    async fn test_harness_query_times_out_instead_of_hanging_forever() {
        let (_fake_bin_dir, fake_command) = write_hanging_fake_harness_binary();

        let config = ImpulseAgentConfig::harness(ImpulseHarness::ClaudeCode);
        let agent = ImpulseAgent::new(config)
            .expect("harness agent should construct")
            .with_test_harness_command(fake_command);

        let start = std::time::Instant::now();
        let result = agent
            .harness_query_structured_with_timeout(
                "system",
                "hello",
                &[],
                None,
                Duration::from_millis(300),
            )
            .await;
        let elapsed = start.elapsed();

        match result {
            Err(AgentError::HarnessTimedOut {
                command,
                seconds: _,
            }) => {
                assert!(
                    command.ends_with("claude"),
                    "timeout must identify the injected harness executable: {command}"
                );
            }
            other => panic!("expected HarnessTimedOut, got: {other:?}"),
        }
        assert!(
            elapsed < Duration::from_secs(5),
            "timeout should fire well before the fake harness's 30s sleep, took {elapsed:?}"
        );
    }

    /// Writes an executable wrapper script that backgrounds a `sleep`
    /// grandchild, publishes `"$$\n$child\n"` (wrapper pid, grandchild pid)
    /// to `pid_file`, then blocks in `wait` like a hung harness CLI. The
    /// pids let the proofs below observe only processes this test owns.
    #[cfg(unix)]
    fn write_pid_publishing_fake_harness(
    ) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let script_path = dir.path().join("claude");
        let pid_file = dir.path().join("harness-pids");
        std::fs::write(
            &script_path,
            format!(
                "#!/bin/sh\nsleep 60 &\nchild=$!\nprintf '%s\\n%s\\n' \"$$\" \"$child\" > \"{}\"\nwait\n",
                pid_file.display()
            ),
        )
        .expect("write fake harness script");
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script_path)
                .expect("stat fake harness script")
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script_path, perms).expect("chmod fake harness script");
        }
        (dir, script_path, pid_file)
    }

    /// Writes an executable fake harness named `claude` running `body`.
    #[cfg(unix)]
    fn write_fake_harness(body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let script_path = dir.path().join("claude");
        std::fs::write(&script_path, format!("#!/bin/sh\n{body}\n"))
            .expect("write fake harness script");
        let mut perms = std::fs::metadata(&script_path)
            .expect("stat fake harness script")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script_path, perms).expect("chmod fake harness script");
        (dir, script_path)
    }

    /// Regression: after `output()` became `spawn()` + `wait_with_output()`
    /// the child's stdout was inherited instead of piped, so every successful
    /// harness reply came back empty.
    #[tokio::test]
    #[cfg(unix)]
    async fn test_harness_query_returns_the_harness_reply() {
        let (_dir, script_path) =
            write_fake_harness(r#"printf '{"content":"hello from harness"}'"#);
        let agent = ImpulseAgent::new(ImpulseAgentConfig::harness(ImpulseHarness::ClaudeCode))
            .expect("harness agent should construct")
            .with_test_harness_command(script_path);
        let response = agent
            .harness_query_structured_with_timeout(
                "system",
                "hello",
                &[],
                None,
                Duration::from_secs(30),
            )
            .await
            .expect("harness query should succeed");
        assert_eq!(response.content, "hello from harness");
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_harness_query_failure_reports_the_harness_stderr() {
        let (_dir, script_path) = write_fake_harness("echo 'boom: bad credentials' >&2\nexit 3");
        let agent = ImpulseAgent::new(ImpulseAgentConfig::harness(ImpulseHarness::ClaudeCode))
            .expect("harness agent should construct")
            .with_test_harness_command(script_path);
        let error = agent
            .harness_query_structured_with_timeout(
                "system",
                "hello",
                &[],
                None,
                Duration::from_secs(30),
            )
            .await
            .expect_err("a failing harness must be an error");
        assert!(
            error.to_string().contains("boom: bad credentials"),
            "{error}"
        );
    }

    /// Polls until the fake harness has published both pids. The bound is a
    /// liveness guard for a starved machine, not a timing assumption: the
    /// callers below do nothing to the child until this has returned.
    #[cfg(unix)]
    async fn wait_for_published_pids(pid_file: &std::path::Path) -> Vec<u32> {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                // The wrapper writes both lines in one `printf`; requiring the
                // trailing newline rejects a torn read of the second pid.
                if let Some(contents) = std::fs::read_to_string(pid_file)
                    .ok()
                    .filter(|contents| contents.ends_with('\n'))
                {
                    let pids = contents
                        .lines()
                        .filter_map(|line| line.parse::<u32>().ok())
                        .collect::<Vec<_>>();
                    if pids.len() == 2 {
                        break pids;
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("fake harness did not publish its wrapper and grandchild pids")
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_harness_query_kills_hung_child_instead_of_orphaning() {
        // Regression test for full process-group cleanup on the explicit
        // timeout path.
        //
        // Ordering is controlled rather than bet on. The query runs with an
        // effectively infinite timeout while the test waits (bounded) for the
        // pid file, then pauses tokio's clock and advances it past the
        // deadline explicitly, so the `HarnessTimedOut` branch fires on the
        // next runtime turn -- and only after both pids are known. The
        // explicit `advance` is deliberate: the paused clock's *auto*-advance
        // is suppressed while any blocking task is alive on the runtime, which
        // would turn a future `spawn_blocking`/`tokio::fs` call in this code
        // path into a silent one-hour hang instead of a failure. The previous
        // shape passed a fixed 2 s timeout and read the pid file afterwards;
        // under load (six concurrent cargo gates on 10 cores) `sh` had not
        // reached its `printf` when the group was killed, and the test failed
        // on its own precondition ("fake harness must publish ... before
        // timeout: NotFound") rather than on the property under test.
        const HARNESS_BUDGET: Duration = Duration::from_secs(3600);
        let (_dir, script_path, pid_file) = write_pid_publishing_fake_harness();
        let config = ImpulseAgentConfig::harness(ImpulseHarness::ClaudeCode);
        let agent = ImpulseAgent::new(config)
            .expect("harness agent should construct")
            .with_test_harness_command(script_path);
        let task = tokio::spawn(async move {
            agent
                .harness_query_structured_with_timeout("system", "hello", &[], None, HARNESS_BUDGET)
                .await
        });

        let pids = wait_for_published_pids(&pid_file).await;

        tokio::time::pause();
        tokio::time::advance(HARNESS_BUDGET).await;
        let result = task.await.expect("harness query task must not panic");
        tokio::time::resume();
        match result {
            Err(AgentError::HarnessTimedOut { command, seconds }) => {
                assert!(
                    command.ends_with("claude"),
                    "timeout must identify the injected harness executable: {command}"
                );
                assert_eq!(
                    seconds,
                    HARNESS_BUDGET.as_secs(),
                    "timeout must report the configured budget"
                );
            }
            other => panic!("expected HarnessTimedOut, got: {other:?}"),
        }

        if let Err(stray) =
            crate::test_support::wait_for_pids_to_exit(&pids, Duration::from_secs(10)).await
        {
            let _ = tokio::process::Command::new("kill")
                .arg("-KILL")
                .args(pids.iter().map(u32::to_string))
                .status()
                .await;
            panic!("expected no orphaned harness processes after timeout; survivors: {stray}");
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn test_aborting_harness_query_kills_the_whole_process_group() {
        let (_dir, script_path, pid_file) = write_pid_publishing_fake_harness();
        let config = ImpulseAgentConfig::harness(ImpulseHarness::ClaudeCode);
        let agent = ImpulseAgent::new(config)
            .expect("harness agent should construct")
            .with_test_harness_command(script_path);
        let task = tokio::spawn(async move {
            agent
                .harness_query_structured_with_timeout(
                    "system",
                    "hello",
                    &[],
                    None,
                    Duration::from_secs(30),
                )
                .await
        });

        let pids = wait_for_published_pids(&pid_file).await;

        task.abort();
        let _ = task.await;
        if let Err(stray) =
            crate::test_support::wait_for_pids_to_exit(&pids, Duration::from_secs(10)).await
        {
            let _ = tokio::process::Command::new("kill")
                .arg("-KILL")
                .args(pids.iter().map(u32::to_string))
                .status()
                .await;
            panic!(
                "aborting a harness query must kill its exact wrapper and grandchild pids; \
                 survivors: {stray}"
            );
        }
    }

    /// Review finding: the API agent always sent temperature 0.7 and a
    /// 4096-token cap, ignoring the configured values.
    #[test]
    fn test_api_agent_takes_its_sampling_from_the_config() {
        let config = ImpulseAgentConfig {
            mode: AgentMode::Api {
                provider: ImpulseProvider::Anthropic,
                model: None,
            },
            api_key: Some("test-key".to_string()),
            temperature: 0.1,
            max_tokens: 1234,
            ..ImpulseAgentConfig::default()
        };
        let agent = ImpulseAgent::new(config).expect("API agent");
        let inner = agent.inner.as_ref().expect("API mode has an inner agent");
        assert_eq!(inner.temperature, 0.1);
        assert_eq!(inner.max_tokens, Some(1234));
    }

    /// Each request's temperature and token cap, in order.
    type SamplingLog = std::sync::Arc<std::sync::Mutex<Vec<(f32, Option<u32>)>>>;

    /// Records the sampling of every request.
    struct SamplingRecorder {
        sampling: SamplingLog,
    }

    #[async_trait::async_trait]
    impl LlmProvider for SamplingRecorder {
        fn name(&self) -> &str {
            "sampling-recorder"
        }
        fn default_model(&self) -> &str {
            "sampling-recorder-model"
        }
        async fn chat(
            &self,
            request: crate::llm_backends::ChatRequest,
        ) -> AgentResult<crate::llm_backends::ChatResponse> {
            self.sampling
                .lock()
                .unwrap()
                .push((request.temperature, request.max_tokens));
            Ok(crate::llm_backends::ChatResponse {
                content: "ok".to_string(),
                model: request.model,
                usage: crate::llm_backends::Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                    ..Default::default()
                },
                stop_reason: crate::llm_backends::StopReason::EndTurn,
                tool_calls: Vec::new(),
            })
        }
        fn supported_models(&self) -> Vec<&str> {
            vec!["sampling-recorder-model"]
        }
    }

    /// Verification finding: the test seam kept sending 0.7 and 4096 after
    /// `new` started honouring the config, and the config's 2048 default
    /// halved the API agent's replies.
    #[tokio::test]
    async fn test_the_test_seam_sends_the_config_sampling() {
        let sampling = SamplingLog::default();
        let mut agent = ImpulseAgent::with_test_provider(Box::new(SamplingRecorder {
            sampling: std::sync::Arc::clone(&sampling),
        }));
        agent.query("system", "question").await.unwrap();
        let default = ImpulseAgentConfig::default();
        assert_eq!(default.max_tokens, 4096);
        assert_eq!(
            *sampling.lock().unwrap(),
            [(default.temperature, Some(default.max_tokens))]
        );
    }

    #[test]
    fn test_impulse_provider_wire_names_match_as_str() {
        crate::test_support::assert_wire_names_match_str_api(
            &[
                ImpulseProvider::Anthropic,
                ImpulseProvider::OpenAi,
                ImpulseProvider::Minimax,
            ],
            None,
            |v| {
                assert_eq!(ImpulseProvider::parse(v.as_str()), Some(*v));
                v.as_str().to_string()
            },
        );
    }

    #[test]
    fn test_impulse_harness_wire_names_differ_from_as_str_for_opencode() {
        // Pinned, not aliased. kebab-case splits OpenCode into "open-code";
        // `as_str` says "opencode". Config and CLI input reach a harness
        // through `ImpulseHarness::parse` (`resolve_from_config`), which
        // accepts both spellings; no serde input path carries an
        // `AgentMode`/`ImpulseHarness`, so the serde name is never read back.
        let rows = crate::test_support::wire_vs_str_api(
            &[
                ImpulseHarness::ClaudeCode,
                ImpulseHarness::OpenCode,
                ImpulseHarness::Codex,
                ImpulseHarness::Gemini,
            ],
            None,
            |v| v.as_str().to_string(),
        );
        assert_eq!(
            rows,
            crate::test_support::expected_rows(&[
                ("claude-code", "claude-code", true),
                ("open-code", "opencode", false),
                ("codex", "codex", true),
                ("gemini", "gemini", true),
            ])
        );
        for (wire, _, _) in &rows {
            assert!(
                ImpulseHarness::parse(wire).is_some(),
                "parse rejects {wire}"
            );
        }
    }
}
