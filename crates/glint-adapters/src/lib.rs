pub mod anthropic;
pub mod gemini;
pub mod ollama;
pub mod openai;
pub mod tokens;

use glint_protocol::{
    calculate_cost_usd, ContentBlock, Provider, TimingMetrics, ToolDefinition, UnifiedMessage,
    UnifiedTurn, UnifiedUsage,
};
use serde_json::Value;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum AdapterError {
    #[error("invalid JSON payload: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported or unrecognized LLM endpoint: {0}")]
    UnsupportedEndpoint(String),
    #[error("protocol parse error: {0}")]
    Parse(String),
}

/// Output chunk emitted incrementally by an SSE / NDJSON stream state machine.
#[derive(Debug, Clone, Default)]
pub struct StreamDeltaChunk {
    pub text_delta: String,
    pub thinking_delta: String,
    pub tool_call_name: Option<String>,
    pub has_content: bool,
    pub finished: bool,
}

/// Parsed incoming LLM request prior to response completion.
#[derive(Debug, Clone)]
pub struct ParsedRequest {
    pub provider: Provider,
    pub model: String,
    pub system_blocks: Vec<ContentBlock>,
    pub tools: Vec<ToolDefinition>,
    pub tools_schema_tokens: u32,
    pub system_tokens: u32,
    pub input_messages: Vec<UnifiedMessage>,
    pub is_streaming: bool,
    /// Used by Gemini deterministic pseudo-IDs (`gemini_tc_{turn_idx}_{call_idx}_{name}`).
    pub turn_index_hint: usize,
    /// Protocol variant hint (e.g. `"open_responses"`, `"open_responses_compact"`).
    pub protocol_variant: Option<String>,
    /// True when request targets `POST /v1/responses/compact`.
    pub is_compaction: bool,
}

/// Trait implemented by streaming SSE/NDJSON response parsers for all 4 providers.
pub trait StreamParser: Send {
    /// Feed a raw chunk of bytes from upstream (may contain partial SSE/NDJSON lines).
    fn feed(&mut self, chunk: &[u8]) -> Vec<StreamDeltaChunk>;

    /// Finalize stream parsing and produce the completed output message, usage, and model name.
    fn finish(self: Box<Self>) -> StreamFinished;
}

/// Final state returned when an SSE/NDJSON stream completes.
#[derive(Debug, Clone)]
pub struct StreamFinished {
    pub model: Option<String>,
    pub output_message: UnifiedMessage,
    pub usage: UnifiedUsage,
    pub sse_event_count: u32,
    pub sse_events_preview: Vec<String>,
    pub error_message: Option<String>,
    pub assistant_phase: Option<String>,
    pub item_statuses: Vec<glint_protocol::ResponseItemStatus>,
    pub compaction_before_tokens: Option<u32>,
}

/// Detect which provider handles a given request host + path.
pub fn detect_provider(host: &str, path: &str) -> Option<Provider> {
    let h = host.to_ascii_lowercase();
    let p = path.to_ascii_lowercase();

    if p.starts_with("/proxy/anthropic") || h.contains("anthropic.com") || p.contains("/v1/messages")
    {
        return Some(Provider::Anthropic);
    }
    if p.starts_with("/proxy/gemini")
        || h.contains("generativelanguage.googleapis.com")
        || p.contains("generatecontent")
    {
        return Some(Provider::Gemini);
    }
    if p.starts_with("/proxy/ollama")
        || h.ends_with(":11434")
        || p == "/api/chat"
        || p == "/api/generate"
        || p.starts_with("/api/chat")
        || p.starts_with("/api/generate")
    {
        return Some(Provider::Ollama);
    }
    if p.starts_with("/proxy/openai")
        || p.starts_with("/proxy/open-responses")
        || h.contains("openai.com")
        || h.contains("deepseek.com")
        || h.contains("openrouter.ai")
        || h.contains("groq.com")
        || h.contains("together.xyz")
        || h.contains("mistral.ai")
        || h.contains("api.x.ai")
        || h.contains("router.huggingface.co")
        || h.contains("ai-gateway.vercel.sh")
        || h.contains("bedrock-runtime")
        || h.contains("databricks.com")
        || p.contains("/chat/completions")
        || p.contains("/v1/responses")
        || p.contains("/responses")
    {
        return Some(Provider::OpenAI);
    }
    None
}

/// Parse an incoming LLM request body into a normalized `ParsedRequest`.
pub fn parse_request(
    provider: Provider,
    path: &str,
    body: &[u8],
) -> Result<ParsedRequest, AdapterError> {
    let json: Value = serde_json::from_slice(body)?;
    let mut parsed = match provider {
        Provider::OpenAI => openai::parse_request(&json, path)?,
        Provider::Anthropic => anthropic::parse_request(&json)?,
        Provider::Gemini => gemini::parse_request(&json, path)?,
        Provider::Ollama => ollama::parse_request(&json)?,
    };

    // Estimate tool schema tokens & system tokens locally via tiktoken-rs
    let mut total_tool_tokens = 0u32;
    for tool in &mut parsed.tools {
        let serialized = serde_json::to_string(tool).unwrap_or_default();
        let est = tokens::count_tokens(&serialized);
        tool.estimated_tokens = est;
        total_tool_tokens = total_tool_tokens.saturating_add(est);
    }
    parsed.tools_schema_tokens = total_tool_tokens;

    let system_text: String = parsed
        .system_blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    parsed.system_tokens = tokens::count_tokens(&system_text);

    Ok(parsed)
}

/// Create a provider-specific streaming parser for an active request.
pub fn create_stream_parser(
    provider: Provider,
    path: &str,
    turn_index_hint: usize,
) -> Box<dyn StreamParser> {
    match provider {
        Provider::OpenAI => {
            if path.contains("/responses") {
                Box::new(openai::OpenAiResponsesStreamParser::new())
            } else {
                Box::new(openai::OpenAiChatStreamParser::new())
            }
        }
        Provider::Anthropic => Box::new(anthropic::AnthropicStreamParser::new()),
        Provider::Gemini => Box::new(gemini::GeminiStreamParser::new(turn_index_hint)),
        Provider::Ollama => Box::new(ollama::OllamaStreamParser::new()),
    }
}

/// Parse a non-streaming complete HTTP response body into `StreamFinished`.
pub fn parse_non_streaming_response(
    provider: Provider,
    path: &str,
    body: &[u8],
    turn_index_hint: usize,
) -> Result<StreamFinished, AdapterError> {
    let json: Value = serde_json::from_slice(body)?;
    match provider {
        Provider::OpenAI => openai::parse_non_streaming_response(&json, path),
        Provider::Anthropic => anthropic::parse_non_streaming_response(&json),
        Provider::Gemini => gemini::parse_non_streaming_response(&json, turn_index_hint),
        Provider::Ollama => ollama::parse_non_streaming_response(&json),
    }
}

/// Assemble a complete `UnifiedTurn` from parsed request + completed response + timing,
/// automatically running the local OWASP Agentic Top 10 (2026) security linter.
pub fn build_unified_turn(
    req: &ParsedRequest,
    finished: StreamFinished,
    ttft_ms: u64,
    total_ms: u64,
    status_code: u16,
) -> UnifiedTurn {
    let model = finished
        .model
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| req.model.clone());
    let mut turn = UnifiedTurn::new(req.provider, model);
    turn.protocol_variant = req.protocol_variant.clone();
    turn.context_compacted = req.is_compaction;
    turn.assistant_phase = finished.assistant_phase;
    turn.item_statuses = finished.item_statuses;
    turn.compaction_before_tokens = finished.compaction_before_tokens;
    turn.system_blocks = req.system_blocks.clone();
    turn.tools = req.tools.clone();
    turn.tools_schema_tokens = req.tools_schema_tokens;
    turn.system_tokens = req.system_tokens;
    turn.input_messages = req.input_messages.clone();
    turn.output_message = finished.output_message;
    turn.usage = finished.usage;
    let tps = TimingMetrics::compute_tps(turn.usage.output_tokens, ttft_ms, total_ms);
    turn.timing = TimingMetrics {
        ttft_ms,
        total_ms,
        tps,
    };
    turn.cost_usd = calculate_cost_usd(turn.provider, &turn.model, &turn.usage);
    turn.status_code = status_code;
    turn.has_error = status_code >= 400 || finished.error_message.is_some();
    turn.error_message = finished.error_message;
    turn.is_streaming = false;
    turn.security_findings = glint_protocol::lint_turn_security(&turn);
    turn
}

/// Translate a `UnifiedTurn` (typically edited/mocked for replay) into a target provider's JSON request payload.
#[allow(clippy::too_many_arguments)]
pub fn serialize_replay_request(
    target_provider: Provider,
    target_model: &str,
    system_blocks: &[ContentBlock],
    tools: &[ToolDefinition],
    input_messages: &[UnifiedMessage],
    max_tokens: Option<u32>,
    temperature: Option<f64>,
    stream: bool,
) -> Value {
    // Filter out muted messages before serializing (spec §5.3)
    let active_messages: Vec<&UnifiedMessage> =
        input_messages.iter().filter(|m| !m.muted).collect();

    match target_provider {
        Provider::OpenAI => openai::serialize_request(
            target_model,
            system_blocks,
            tools,
            &active_messages,
            max_tokens,
            temperature,
            stream,
        ),
        Provider::Anthropic => anthropic::serialize_request(
            target_model,
            system_blocks,
            tools,
            &active_messages,
            max_tokens,
            temperature,
            stream,
        ),
        Provider::Gemini => gemini::serialize_request(
            target_model,
            system_blocks,
            tools,
            &active_messages,
            max_tokens,
            temperature,
        ),
        Provider::Ollama => ollama::serialize_request(
            target_model,
            system_blocks,
            tools,
            &active_messages,
            temperature,
            stream,
        ),
    }
}
