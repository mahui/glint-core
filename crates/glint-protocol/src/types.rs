use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Default field truncation threshold for UI event streams and list queries (8KB per spec §5.2).
pub const UI_TRUNCATE_THRESHOLD_BYTES: usize = 8 * 1024;

/// Default payload offload threshold for `glint-tap` IPC frames (256KB per spec §3.4).
pub const TAP_OFFLOAD_THRESHOLD_BYTES: usize = 256 * 1024;

/// Supported LLM providers normalized by Glint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    OpenAI,
    Anthropic,
    Gemini,
    Ollama,
}

impl Provider {
    pub fn as_str(&self) -> &'static str {
        match self {
            Provider::OpenAI => "openai",
            Provider::Anthropic => "anthropic",
            Provider::Gemini => "gemini",
            Provider::Ollama => "ollama",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Provider::OpenAI => "OpenAI",
            Provider::Anthropic => "Anthropic",
            Provider::Gemini => "Gemini",
            Provider::Ollama => "Ollama",
        }
    }
}

impl std::fmt::Display for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Provider {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "openai" | "deepseek" | "openrouter" | "vllm" | "lmstudio" => Ok(Provider::OpenAI),
            "anthropic" | "claude" => Ok(Provider::Anthropic),
            "gemini" | "google" => Ok(Provider::Gemini),
            "ollama" => Ok(Provider::Ollama),
            other => Err(format!("unknown provider: {other}")),
        }
    }
}

/// Normalized conversation role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
    Tool,
}

impl Role {
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }
}

/// Protocol-level truncation envelope for fields exceeding 8KB (spec §5.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TruncatedField {
    pub is_truncated: bool,
    pub preview: String,
    pub byte_size: usize,
    pub estimated_tokens: u32,
    pub blob_hash: String,
}

/// Normalized content block within a system prompt or message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        truncated: Option<TruncatedField>,
    },
    Thinking {
        thinking: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        truncated: Option<TruncatedField>,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        raw_arguments: Option<String>,
    },
    ToolResult {
        tool_call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        content: String,
        #[serde(default)]
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        truncated: Option<TruncatedField>,
    },
    Image {
        media_type: String,
        /// Either a data URL, HTTP URL, or base64 prefix/preview when truncated.
        data: String,
        #[serde(default)]
        byte_size: usize,
        #[serde(default)]
        is_base64: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blob_hash: Option<String>,
    },
}

impl ContentBlock {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            cache_control: None,
            truncated: None,
        }
    }

    pub fn thinking(thinking: impl Into<String>) -> Self {
        Self::Thinking {
            thinking: thinking.into(),
            signature: None,
            truncated: None,
        }
    }

    pub fn has_cache_control(&self) -> bool {
        match self {
            ContentBlock::Text { cache_control, .. }
            | ContentBlock::ToolResult { cache_control, .. } => cache_control.is_some(),
            _ => false,
        }
    }

    pub fn approx_byte_len(&self) -> usize {
        match self {
            ContentBlock::Text { text, truncated, .. } => {
                truncated.as_ref().map(|t| t.byte_size).unwrap_or(text.len())
            }
            ContentBlock::Thinking {
                thinking,
                truncated,
                ..
            } => truncated
                .as_ref()
                .map(|t| t.byte_size)
                .unwrap_or(thinking.len()),
            ContentBlock::ToolCall {
                name,
                arguments,
                raw_arguments,
                ..
            } => {
                name.len()
                    + raw_arguments
                        .as_ref()
                        .map(|s| s.len())
                        .unwrap_or_else(|| arguments.to_string().len())
            }
            ContentBlock::ToolResult {
                content, truncated, ..
            } => truncated
                .as_ref()
                .map(|t| t.byte_size)
                .unwrap_or(content.len()),
            ContentBlock::Image {
                data, byte_size, ..
            } => {
                if *byte_size > 0 {
                    *byte_size
                } else {
                    data.len()
                }
            }
        }
    }
}

/// Normalized tool definition sent in an LLM request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub input_schema: Value,
    #[serde(default)]
    pub estimated_tokens: u32,
}

/// Normalized message inside `UnifiedTurn`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnifiedMessage {
    pub role: Role,
    pub blocks: Vec<ContentBlock>,
    /// Optional replay-only flag indicating this message should be skipped.
    #[serde(default, skip_serializing_if = "is_false")]
    pub muted: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl UnifiedMessage {
    pub fn new(role: Role, blocks: Vec<ContentBlock>) -> Self {
        Self {
            role,
            blocks,
            muted: false,
        }
    }

    pub fn text(role: Role, text: impl Into<String>) -> Self {
        Self::new(role, vec![ContentBlock::text(text)])
    }

    pub fn combined_text(&self) -> String {
        self.blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Normalized token usage metrics.
///
/// Invariant across all providers:
/// - `input_tokens` represents TOTAL context input tokens (including cached read & cache write).
///   * OpenAI: `prompt_tokens` (already includes `cached_tokens`)
///   * Anthropic: `raw_input_tokens + cache_read_input_tokens + cache_creation_input_tokens`
///   * Gemini: `promptTokenCount` (already includes `cachedContentTokenCount`)
///   * Ollama: `prompt_eval_count`
/// - `cached_input_tokens`: tokens served from prompt cache.
/// - `cache_write_tokens`: Anthropic cache creation tokens (0 for other providers).
/// - `output_tokens`: output tokens generated.
/// - `reasoning_tokens`: thinking/reasoning tokens consumed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedUsage {
    pub input_tokens: u32,
    pub cached_input_tokens: u32,
    pub cache_write_tokens: u32,
    pub output_tokens: u32,
    pub reasoning_tokens: u32,
}

impl UnifiedUsage {
    /// Non-cached, non-cache-write base input tokens.
    pub fn uncached_input_tokens(&self) -> u32 {
        self.input_tokens
            .saturating_sub(self.cached_input_tokens)
            .saturating_sub(self.cache_write_tokens)
    }

    /// Uncached + cache write tokens (all newly processed input tokens for context bloat charting).
    pub fn new_input_tokens(&self) -> u32 {
        self.input_tokens.saturating_sub(self.cached_input_tokens)
    }

    /// Total tokens across input and output.
    pub fn total_tokens(&self) -> u32 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// Cache hit ratio in `[0.0, 1.0]`.
    pub fn cache_hit_ratio(&self) -> f64 {
        if self.input_tokens == 0 {
            0.0
        } else {
            (self.cached_input_tokens as f64 / self.input_tokens as f64).clamp(0.0, 1.0)
        }
    }
}

/// Timing & throughput metrics for an LLM turn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct TimingMetrics {
    pub ttft_ms: u64,
    pub total_ms: u64,
    pub tps: f64,
}

impl TimingMetrics {
    pub fn compute_tps(output_tokens: u32, ttft_ms: u64, total_ms: u64) -> f64 {
        if output_tokens == 0 || total_ms == 0 {
            return 0.0;
        }
        let gen_ms = total_ms.saturating_sub(ttft_ms).max(1);
        (output_tokens as f64) / (gen_ms as f64 / 1000.0)
    }
}

/// HTTP & SSE metadata recorded by `glint-proxy`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HttpMetadata {
    pub method: String,
    pub url: String,
    pub status_code: u16,
    #[serde(default)]
    pub request_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub response_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub is_streaming: bool,
    #[serde(default)]
    pub sse_event_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sse_events_preview: Option<Vec<String>>,
}

/// Open Responses v2 atomic item status metadata (`in_progress` | `completed` | `failed`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseItemStatus {
    pub id: String,
    pub item_type: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
}

/// Core normalized LLM turn representing one request/response cycle (spec §3.2 + Open Responses v2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnifiedTurn {
    pub id: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_turn_id: Option<String>,
    #[serde(default)]
    pub is_replay: bool,
    #[serde(default)]
    pub context_compacted: bool,
    #[serde(default)]
    pub client_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    pub provider: Provider,
    pub model: String,
    /// Protocol variant hint: e.g. `"open_responses"`, `"open_responses_ws"`, `"open_responses_compact"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol_variant: Option<String>,
    /// Open Responses v2 optional assistant `phase` field (e.g. `"commentary"` | `"final_answer"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_phase: Option<String>,
    /// Open Responses v2 Item state machine records.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub item_statuses: Vec<ResponseItemStatus>,
    /// Token count prior to `POST /v1/responses/compact` when this turn is a compaction event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_before_tokens: Option<u32>,
    #[serde(default)]
    pub system_blocks: Vec<ContentBlock>,
    #[serde(default)]
    pub tools: Vec<ToolDefinition>,
    /// Locally estimated token baseline for tool schema definitions (`tiktoken-rs`).
    #[serde(default)]
    pub tools_schema_tokens: u32,
    #[serde(default)]
    pub system_tokens: u32,
    #[serde(default)]
    pub input_messages: Vec<UnifiedMessage>,
    pub output_message: UnifiedMessage,
    #[serde(default)]
    pub usage: UnifiedUsage,
    #[serde(default)]
    pub timing: TimingMetrics,
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default)]
    pub status_code: u16,
    #[serde(default)]
    pub has_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_hash: Option<String>,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_request_blob_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_response_blob_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_meta: Option<HttpMetadata>,
    #[serde(default)]
    pub is_streaming: bool,
    /// OWASP Agentic Top 10 (2026) local security diagnostics detected on this turn.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub security_findings: Vec<crate::security::SecurityFinding>,
}

impl UnifiedTurn {
    pub fn new(provider: Provider, model: impl Into<String>) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: String::new(),
            parent_turn_id: None,
            is_replay: false,
            context_compacted: false,
            client_name: "unknown".to_string(),
            workspace_path: None,
            provider,
            model: model.into(),
            protocol_variant: None,
            assistant_phase: None,
            item_statuses: Vec::new(),
            compaction_before_tokens: None,
            system_blocks: Vec::new(),
            tools: Vec::new(),
            tools_schema_tokens: 0,
            system_tokens: 0,
            input_messages: Vec::new(),
            output_message: UnifiedMessage::new(Role::Assistant, Vec::new()),
            usage: UnifiedUsage::default(),
            timing: TimingMetrics::default(),
            cost_usd: 0.0,
            status_code: 200,
            has_error: false,
            error_message: None,
            prefix_hash: None,
            end_hash: None,
            created_at_ms: chrono::Utc::now().timestamp_millis(),
            raw_request_blob_hash: None,
            raw_response_blob_hash: None,
            http_meta: None,
            is_streaming: false,
            security_findings: Vec::new(),
        }
    }
}

/// Lightweight session summary for left-pane tree & SQLite hot table.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub client_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    pub started_at_ms: i64,
    pub updated_at_ms: i64,
    pub total_cost_usd: f64,
    pub turn_count: u32,
    #[serde(default)]
    pub mcp_event_count: u32,
}

/// Lightweight turn summary for hot table & prompt tree rendering without large payloads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnSummary {
    pub id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_turn_id: Option<String>,
    pub is_replay: bool,
    pub context_compacted: bool,
    pub provider: Provider,
    pub model: String,
    pub ttft_ms: u64,
    pub total_ms: u64,
    pub tps: f64,
    pub tools_schema_tokens: u32,
    pub system_tokens: u32,
    pub usage: UnifiedUsage,
    pub cost_usd: f64,
    pub status_code: u16,
    pub has_error: bool,
    pub created_at_ms: i64,
    /// Brief user/assistant snippet for tree label.
    pub preview: String,
    /// True if token input spiked sharply vs parent turn.
    #[serde(default)]
    pub token_spike: bool,
    /// Index of the largest input block (culprit) for chart-to-card linkage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub culprit_message_index: Option<usize>,
    #[serde(default)]
    pub is_streaming: bool,
    /// Count of OWASP Agentic Top 10 findings flagged on this turn.
    #[serde(default)]
    pub security_alert_count: u32,
}

/// Incremental real-time patch pushed through the 33ms frame coalescer (spec §5.1).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StreamPatch {
    TurnStarted {
        summary: TurnSummary,
        session: SessionSummary,
    },
    TurnDelta {
        turn_id: String,
        session_id: String,
        #[serde(default)]
        text_delta: String,
        #[serde(default)]
        thinking_delta: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttft_ms: Option<u64>,
    },
    TurnMetaUpdated {
        summary: TurnSummary,
        session: SessionSummary,
    },
    McpEventAdded {
        event: crate::ipc::McpEvent,
    },
    HookEventAdded {
        event: crate::ipc::HookEvent,
    },
    A2aEventAdded {
        event: crate::agent_protocols::A2aEvent,
    },
    AgUiEventAdded {
        event: crate::agent_protocols::AgUiEvent,
    },
}

/// Coalesced 33ms frame batch emitted to real-time UI/CLI subscribers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreamBatch {
    pub seq: u64,
    pub emitted_at_ms: i64,
    pub patches: Vec<StreamPatch>,
    pub today_cost_usd: f64,
}

/// Dedicated Replay streaming batch event sent over Tauri `Channel<ReplayBatchEvent>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReplayBatchEvent {
    Started {
        job_id: String,
        target_id: String,
        provider: Provider,
        model: String,
    },
    Delta {
        job_id: String,
        target_id: String,
        #[serde(default)]
        text_delta: String,
        #[serde(default)]
        thinking_delta: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttft_ms: Option<u64>,
        #[serde(default)]
        elapsed_ms: u64,
    },
    Completed {
        job_id: String,
        target_id: String,
        turn: Box<UnifiedTurn>,
    },
    Error {
        job_id: String,
        target_id: String,
        message: String,
    },
    Cancelled {
        job_id: String,
    },
}

/// Compute SHA-256 hex digest of bytes.
pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// Fast approximate token count fallback (~4 chars/token) when full tiktoken isn't needed.
pub fn fast_estimate_tokens(text: &str) -> u32 {
    if text.is_empty() {
        return 0;
    }
    ((text.len() as f64) / 3.8).ceil() as u32
}

/// Safely truncate UTF-8 string to at most `max_bytes` without splitting a char boundary.
pub fn truncate_utf8_preview(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// Create a `TruncatedField` descriptor if `content` exceeds `threshold_bytes`.
pub fn maybe_truncate_field(
    content: &str,
    threshold_bytes: usize,
    blob_hash: String,
) -> Option<TruncatedField> {
    if content.len() <= threshold_bytes {
        return None;
    }
    Some(TruncatedField {
        is_truncated: true,
        preview: truncate_utf8_preview(content, 1024),
        byte_size: content.len(),
        estimated_tokens: fast_estimate_tokens(content),
        blob_hash,
    })
}
