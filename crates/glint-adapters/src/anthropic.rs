use crate::{AdapterError, ParsedRequest, StreamDeltaChunk, StreamFinished, StreamParser};
use glint_protocol::{
    ContentBlock, Provider, Role, ToolDefinition, UnifiedMessage, UnifiedUsage,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Parse Anthropic `/v1/messages` request body into normalized `ParsedRequest`.
pub fn parse_request(json: &Value) -> Result<ParsedRequest, AdapterError> {
    let model = json
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("claude-3-7-sonnet")
        .to_string();
    let is_streaming = json
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // Top-level system: string OR array of { type: "text", text, cache_control }
    let mut system_blocks = Vec::new();
    match json.get("system") {
        Some(Value::String(s)) if !s.is_empty() => {
            system_blocks.push(ContentBlock::text(s.clone()));
        }
        Some(Value::Array(arr)) => {
            for b in arr {
                if let Some(t) = b.get("text").and_then(|v| v.as_str()) {
                    system_blocks.push(ContentBlock::Text {
                        text: t.to_string(),
                        cache_control: b.get("cache_control").cloned(),
                        truncated: None,
                    });
                }
            }
        }
        _ => {}
    }

    let mut input_messages = Vec::new();
    if let Some(messages) = json.get("messages").and_then(|v| v.as_array()) {
        for msg in messages {
            let role = match msg.get("role").and_then(|v| v.as_str()).unwrap_or("user") {
                "assistant" => Role::Assistant,
                _ => Role::User,
            };
            let blocks = extract_anthropic_blocks(msg.get("content"));
            input_messages.push(UnifiedMessage::new(role, blocks));
        }
    }

    let mut tools = Vec::new();
    if let Some(arr) = json.get("tools").and_then(|v| v.as_array()) {
        for t in arr {
            let name = t
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("unnamed_tool")
                .to_string();
            let description = t
                .get("description")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let input_schema = t
                .get("input_schema")
                .cloned()
                .unwrap_or_else(|| json!({"type": "object"}));
            tools.push(ToolDefinition {
                name,
                description,
                input_schema,
                estimated_tokens: 0,
            });
        }
    }

    let turn_index_hint = input_messages.len();
    Ok(ParsedRequest {
        provider: Provider::Anthropic,
        model,
        system_blocks,
        tools,
        tools_schema_tokens: 0,
        system_tokens: 0,
        input_messages,
        is_streaming,
        turn_index_hint,
        protocol_variant: None,
        is_compaction: false,
    })
}

fn extract_anthropic_blocks(content: Option<&Value>) -> Vec<ContentBlock> {
    let mut blocks = Vec::new();
    match content {
        Some(Value::String(s)) => {
            if !s.is_empty() {
                blocks.push(ContentBlock::text(s.clone()));
            }
        }
        Some(Value::Array(arr)) => {
            for b in arr {
                let btype = b.get("type").and_then(|v| v.as_str()).unwrap_or("text");
                match btype {
                    "text" => {
                        if let Some(t) = b.get("text").and_then(|v| v.as_str()) {
                            blocks.push(ContentBlock::Text {
                                text: t.to_string(),
                                cache_control: b.get("cache_control").cloned(),
                                truncated: None,
                            });
                        }
                    }
                    "thinking" => {
                        let thinking = b
                            .get("thinking")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let signature = b
                            .get("signature")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                        blocks.push(ContentBlock::Thinking {
                            thinking,
                            signature,
                            truncated: None,
                        });
                    }
                    "tool_use" => {
                        let id = b
                            .get("id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let name = b
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown")
                            .to_string();
                        let input = b.get("input").cloned().unwrap_or(json!({}));
                        blocks.push(ContentBlock::ToolCall {
                            id,
                            name,
                            arguments: input,
                            raw_arguments: None,
                        });
                    }
                    "tool_result" => {
                        let tool_call_id = b
                            .get("tool_use_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let is_error = b
                            .get("is_error")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let content = match b.get("content") {
                            Some(Value::String(s)) => s.clone(),
                            Some(Value::Array(items)) => items
                                .iter()
                                .filter_map(|it| it.get("text").and_then(|v| v.as_str()))
                                .collect::<Vec<_>>()
                                .join("\n"),
                            Some(other) => other.to_string(),
                            None => String::new(),
                        };
                        blocks.push(ContentBlock::ToolResult {
                            tool_call_id,
                            name: None,
                            content,
                            is_error,
                            cache_control: b.get("cache_control").cloned(),
                            truncated: None,
                        });
                    }
                    "image" => {
                        let source = b.get("source");
                        let media_type = source
                            .and_then(|s| s.get("media_type"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("image/png")
                            .to_string();
                        let data = source
                            .and_then(|s| s.get("data"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let byte_size = data.len();
                        blocks.push(ContentBlock::Image {
                            media_type,
                            data,
                            byte_size,
                            is_base64: true,
                            blob_hash: None,
                        });
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    blocks
}

#[derive(Debug)]
enum PartialAnthropicBlock {
    Text(String),
    Thinking {
        thinking: String,
        signature: String,
    },
    ToolUse {
        id: String,
        name: String,
        input_json: String,
    },
}

/// Anthropic Messages SSE state machine (spec §3.2).
/// Tracks `message_start` -> `content_block_start` -> `content_block_delta` -> `content_block_stop`
/// -> `message_delta`, merging input/cache usage from `message_start` with output usage from `message_delta`.
pub struct AnthropicStreamParser {
    line_buf: String,
    current_event: Option<String>,
    model: Option<String>,
    blocks: BTreeMap<u32, PartialAnthropicBlock>,
    raw_input_tokens: u32,
    cached_input_tokens: u32,
    cache_write_tokens: u32,
    output_tokens: u32,
    sse_event_count: u32,
    sse_events_preview: Vec<String>,
    error_message: Option<String>,
}

impl AnthropicStreamParser {
    pub fn new() -> Self {
        Self {
            line_buf: String::new(),
            current_event: None,
            model: None,
            blocks: BTreeMap::new(),
            raw_input_tokens: 0,
            cached_input_tokens: 0,
            cache_write_tokens: 0,
            output_tokens: 0,
            sse_event_count: 0,
            sse_events_preview: Vec::new(),
            error_message: None,
        }
    }

    fn merge_usage(&mut self, u: &Value) {
        if let Some(v) = u.get("input_tokens").and_then(|v| v.as_u64()) {
            self.raw_input_tokens = v as u32;
        }
        if let Some(v) = u.get("cache_read_input_tokens").and_then(|v| v.as_u64()) {
            self.cached_input_tokens = v as u32;
        }
        if let Some(v) = u.get("cache_creation_input_tokens").and_then(|v| v.as_u64()) {
            self.cache_write_tokens = v as u32;
        }
        if let Some(v) = u.get("output_tokens").and_then(|v| v.as_u64()) {
            self.output_tokens = self.output_tokens.max(v as u32);
        }
    }

    fn process_line(&mut self, line: &str) -> Option<StreamDeltaChunk> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            self.current_event = None;
            return None;
        }
        if let Some(ev) = trimmed.strip_prefix("event:") {
            self.current_event = Some(ev.trim().to_string());
            return None;
        }
        let data = trimmed.strip_prefix("data:")?.trim();
        self.sse_event_count += 1;
        if self.sse_events_preview.len() < 40 {
            let label = self.current_event.as_deref().unwrap_or("data");
            self.sse_events_preview.push(format!(
                "[{label}] {}",
                glint_protocol::truncate_utf8_preview(data, 360)
            ));
        }

        let val: Value = serde_json::from_str(data).ok()?;
        let ev_type = val
            .get("type")
            .and_then(|v| v.as_str())
            .or(self.current_event.as_deref())
            .unwrap_or("");

        let mut chunk = StreamDeltaChunk::default();
        match ev_type {
            "message_start" => {
                if let Some(msg) = val.get("message") {
                    if let Some(m) = msg.get("model").and_then(|v| v.as_str()) {
                        self.model = Some(m.to_string());
                    }
                    if let Some(u) = msg.get("usage") {
                        self.merge_usage(u);
                    }
                }
            }
            "content_block_start" => {
                let idx = val.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                if let Some(cb) = val.get("content_block") {
                    match cb.get("type").and_then(|v| v.as_str()).unwrap_or("text") {
                        "thinking" => {
                            let initial = cb
                                .get("thinking")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            if !initial.is_empty() {
                                chunk.thinking_delta.push_str(&initial);
                                chunk.has_content = true;
                            }
                            self.blocks.insert(
                                idx,
                                PartialAnthropicBlock::Thinking {
                                    thinking: initial,
                                    signature: String::new(),
                                },
                            );
                        }
                        "tool_use" => {
                            let id = cb
                                .get("id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let name = cb
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("unknown")
                                .to_string();
                            chunk.tool_call_name = Some(name.clone());
                            chunk.has_content = true;
                            self.blocks.insert(
                                idx,
                                PartialAnthropicBlock::ToolUse {
                                    id,
                                    name,
                                    input_json: String::new(),
                                },
                            );
                        }
                        _ => {
                            let initial = cb
                                .get("text")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            if !initial.is_empty() {
                                chunk.text_delta.push_str(&initial);
                                chunk.has_content = true;
                            }
                            self.blocks.insert(idx, PartialAnthropicBlock::Text(initial));
                        }
                    }
                }
            }
            "content_block_delta" => {
                let idx = val.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                if let Some(delta) = val.get("delta") {
                    match delta.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                        "text_delta" => {
                            if let Some(t) = delta.get("text").and_then(|v| v.as_str()) {
                                if let Some(PartialAnthropicBlock::Text(s)) =
                                    self.blocks.get_mut(&idx)
                                {
                                    s.push_str(t);
                                } else {
                                    self.blocks
                                        .insert(idx, PartialAnthropicBlock::Text(t.to_string()));
                                }
                                chunk.text_delta.push_str(t);
                                chunk.has_content = true;
                            }
                        }
                        "thinking_delta" => {
                            if let Some(t) = delta.get("thinking").and_then(|v| v.as_str()) {
                                if let Some(PartialAnthropicBlock::Thinking { thinking, .. }) =
                                    self.blocks.get_mut(&idx)
                                {
                                    thinking.push_str(t);
                                } else {
                                    self.blocks.insert(
                                        idx,
                                        PartialAnthropicBlock::Thinking {
                                            thinking: t.to_string(),
                                            signature: String::new(),
                                        },
                                    );
                                }
                                chunk.thinking_delta.push_str(t);
                                chunk.has_content = true;
                            }
                        }
                        "signature_delta" => {
                            if let Some(sig) = delta.get("signature").and_then(|v| v.as_str()) {
                                if let Some(PartialAnthropicBlock::Thinking { signature, .. }) =
                                    self.blocks.get_mut(&idx)
                                {
                                    signature.push_str(sig);
                                }
                            }
                        }
                        "input_json_delta" => {
                            if let Some(pj) = delta.get("partial_json").and_then(|v| v.as_str()) {
                                if let Some(PartialAnthropicBlock::ToolUse { input_json, .. }) =
                                    self.blocks.get_mut(&idx)
                                {
                                    input_json.push_str(pj);
                                }
                                chunk.has_content = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
            "message_delta" => {
                if let Some(u) = val.get("usage") {
                    self.merge_usage(u);
                }
            }
            "message_stop" => {
                chunk.finished = true;
            }
            "error" => {
                let msg = val
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(&val.to_string())
                    .to_string();
                self.error_message = Some(msg);
            }
            _ => {}
        }

        if chunk.has_content || chunk.finished {
            Some(chunk)
        } else {
            None
        }
    }
}

impl Default for AnthropicStreamParser {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamParser for AnthropicStreamParser {
    fn feed(&mut self, chunk: &[u8]) -> Vec<StreamDeltaChunk> {
        let mut out = Vec::new();
        self.line_buf.push_str(&String::from_utf8_lossy(chunk));
        while let Some(pos) = self.line_buf.find('\n') {
            let line = self.line_buf[..pos].to_string();
            self.line_buf.drain(..=pos);
            if let Some(delta) = self.process_line(&line) {
                out.push(delta);
            }
        }
        out
    }

    fn finish(mut self: Box<Self>) -> StreamFinished {
        if !self.line_buf.trim().is_empty() {
            let leftover = std::mem::take(&mut self.line_buf);
            self.process_line(&leftover);
        }

        let mut thinking_tokens_est = 0u32;
        let mut blocks = Vec::new();
        for (_, b) in self.blocks {
            match b {
                PartialAnthropicBlock::Text(t) => {
                    if !t.is_empty() {
                        blocks.push(ContentBlock::text(t));
                    }
                }
                PartialAnthropicBlock::Thinking {
                    thinking,
                    signature,
                } => {
                    thinking_tokens_est =
                        thinking_tokens_est.saturating_add(crate::tokens::count_tokens(&thinking));
                    blocks.push(ContentBlock::Thinking {
                        thinking,
                        signature: if signature.is_empty() {
                            None
                        } else {
                            Some(signature)
                        },
                        truncated: None,
                    });
                }
                PartialAnthropicBlock::ToolUse {
                    id,
                    name,
                    input_json,
                } => {
                    let arguments = if input_json.trim().is_empty() {
                        json!({})
                    } else {
                        serde_json::from_str(&input_json)
                            .unwrap_or_else(|_| json!({ "_raw": input_json }))
                    };
                    blocks.push(ContentBlock::ToolCall {
                        id,
                        name,
                        arguments,
                        raw_arguments: if input_json.is_empty() {
                            None
                        } else {
                            Some(input_json)
                        },
                    });
                }
            }
        }

        // Spec §3.2: Anthropic total context = input + cache_read + cache_creation
        let total_input = self
            .raw_input_tokens
            .saturating_add(self.cached_input_tokens)
            .saturating_add(self.cache_write_tokens);

        StreamFinished {
            model: self.model,
            output_message: UnifiedMessage::new(Role::Assistant, blocks),
            usage: UnifiedUsage {
                input_tokens: total_input,
                cached_input_tokens: self.cached_input_tokens,
                cache_write_tokens: self.cache_write_tokens,
                output_tokens: self.output_tokens,
                reasoning_tokens: thinking_tokens_est,
            },
            sse_event_count: self.sse_event_count,
            sse_events_preview: self.sse_events_preview,
            error_message: self.error_message,
            assistant_phase: None,
            item_statuses: Vec::new(),
            compaction_before_tokens: None,
        }
    }
}

/// Parse non-streaming Anthropic Messages JSON response.
pub fn parse_non_streaming_response(json: &Value) -> Result<StreamFinished, AdapterError> {
    if json.get("type").and_then(|v| v.as_str()) == Some("error") || json.get("error").is_some() {
        let msg = json
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|v| v.as_str())
            .unwrap_or(&json.to_string())
            .to_string();
        return Ok(StreamFinished {
            model: None,
            output_message: UnifiedMessage::new(Role::Assistant, vec![]),
            usage: UnifiedUsage::default(),
            sse_event_count: 0,
            sse_events_preview: vec![],
            error_message: Some(msg),
            assistant_phase: None,
            item_statuses: Vec::new(),
            compaction_before_tokens: None,
        });
    }

    let model = json
        .get("model")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let blocks = extract_anthropic_blocks(json.get("content"));

    let u = json.get("usage");
    let raw_in = u
        .and_then(|u| u.get("input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let cache_read = u
        .and_then(|u| u.get("cache_read_input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let cache_write = u
        .and_then(|u| u.get("cache_creation_input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let out_tok = u
        .and_then(|u| u.get("output_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;

    let reasoning_tokens: u32 = blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Thinking { thinking, .. } => Some(crate::tokens::count_tokens(thinking)),
            _ => None,
        })
        .sum();

    Ok(StreamFinished {
        model,
        output_message: UnifiedMessage::new(Role::Assistant, blocks),
        usage: UnifiedUsage {
            input_tokens: raw_in
                .saturating_add(cache_read)
                .saturating_add(cache_write),
            cached_input_tokens: cache_read,
            cache_write_tokens: cache_write,
            output_tokens: out_tok,
            reasoning_tokens,
        },
        sse_event_count: 0,
        sse_events_preview: vec![],
        error_message: None,
        assistant_phase: None,
        item_statuses: Vec::new(),
        compaction_before_tokens: None,
    })
}

/// Serialize normalized turn into an Anthropic `/v1/messages` JSON request for replay.
pub fn serialize_request(
    model: &str,
    system_blocks: &[ContentBlock],
    tools: &[ToolDefinition],
    messages: &[&UnifiedMessage],
    max_tokens: Option<u32>,
    temperature: Option<f64>,
    stream: bool,
) -> Value {
    let mut out_messages: Vec<Value> = Vec::new();

    for msg in messages {
        let role = match msg.role {
            Role::Assistant => "assistant",
            Role::User | Role::Tool => "user",
        };
        let mut content_arr = Vec::new();
        for b in &msg.blocks {
            match b {
                ContentBlock::Text {
                    text,
                    cache_control,
                    ..
                } => {
                    let mut obj = json!({ "type": "text", "text": text });
                    if let Some(cc) = cache_control {
                        obj["cache_control"] = cc.clone();
                    }
                    content_arr.push(obj);
                }
                ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                    ..
                } => {
                    content_arr.push(json!({
                        "type": "tool_use",
                        "id": id,
                        "name": name,
                        "input": arguments,
                    }));
                }
                ContentBlock::ToolResult {
                    tool_call_id,
                    content,
                    is_error,
                    cache_control,
                    ..
                } => {
                    let mut obj = json!({
                        "type": "tool_result",
                        "tool_use_id": tool_call_id,
                        "content": content,
                    });
                    if *is_error {
                        obj["is_error"] = json!(true);
                    }
                    if let Some(cc) = cache_control {
                        obj["cache_control"] = cc.clone();
                    }
                    content_arr.push(obj);
                }
                ContentBlock::Thinking { .. } | ContentBlock::Image { .. } => {}
            }
        }
        if content_arr.is_empty() {
            continue;
        }
        // Merge consecutive messages with the same role (required by Anthropic Messages API)
        if let Some(last) = out_messages.last_mut() {
            if last.get("role").and_then(|v| v.as_str()) == Some(role) {
                if let Some(arr) = last.get_mut("content").and_then(|v| v.as_array_mut()) {
                    arr.extend(content_arr);
                    continue;
                }
            }
        }
        out_messages.push(json!({ "role": role, "content": content_arr }));
    }

    let mut body = json!({
        "model": model,
        "max_tokens": max_tokens.unwrap_or(4096),
        "messages": out_messages,
        "stream": stream,
    });

    if !system_blocks.is_empty() {
        let sys_arr: Vec<Value> = system_blocks
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text {
                    text,
                    cache_control,
                    ..
                } => {
                    let mut obj = json!({ "type": "text", "text": text });
                    if let Some(cc) = cache_control {
                        obj["cache_control"] = cc.clone();
                    }
                    Some(obj)
                }
                _ => None,
            })
            .collect();
        if !sys_arr.is_empty() {
            body["system"] = Value::Array(sys_arr);
        }
    }

    if !tools.is_empty() {
        let anthropic_tools: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description.as_deref().unwrap_or(""),
                    "input_schema": t.input_schema,
                })
            })
            .collect();
        body["tools"] = Value::Array(anthropic_tools);
    }

    if let Some(temp) = temperature {
        body["temperature"] = json!(temp);
    }

    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_anthropic_sse_state_machine_merges_usage_and_thinking() {
        let mut parser = Box::new(AnthropicStreamParser::new());
        let sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"claude-3-7-sonnet-20250219\",\"usage\":{\"input_tokens\":500,\"cache_read_input_tokens\":4000,\"cache_creation_input_tokens\":500,\"output_tokens\":1}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Analyzing prompt...\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_01\",\"name\":\"fetch_doc\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"url\\\":\\\"https://glint.dev\\\"}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":85}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );

        let chunks = parser.feed(sse.as_bytes());
        assert!(chunks.iter().any(|c| c.thinking_delta == "Analyzing prompt..."));
        assert!(chunks.iter().any(|c| c.finished));

        let finished = parser.finish();
        assert_eq!(finished.model.as_deref(), Some("claude-3-7-sonnet-20250219"));
        // input + cache_read + cache_creation = 500 + 4000 + 500 = 5000
        assert_eq!(finished.usage.input_tokens, 5000);
        assert_eq!(finished.usage.cached_input_tokens, 4000);
        assert_eq!(finished.usage.cache_write_tokens, 500);
        assert_eq!(finished.usage.uncached_input_tokens(), 500);
        assert_eq!(finished.usage.output_tokens, 85);
        assert_eq!(finished.output_message.blocks.len(), 2);
    }
}
