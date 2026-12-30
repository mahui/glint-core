use crate::{AdapterError, ParsedRequest, StreamDeltaChunk, StreamFinished, StreamParser};
use glint_protocol::{
    ContentBlock, Provider, Role, ToolDefinition, UnifiedMessage, UnifiedUsage,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Parse OpenAI Chat Completions (`/v1/chat/completions`) or Responses API (`/v1/responses`) request.
pub fn parse_request(json: &Value, path: &str) -> Result<ParsedRequest, AdapterError> {
    if path.contains("/responses") {
        let is_compaction = path.contains("/responses/compact");
        return parse_responses_request(json, is_compaction);
    }

    let model = json
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("gpt-4o")
        .to_string();
    let is_streaming = json
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let mut system_blocks = Vec::new();
    let mut input_messages = Vec::new();

    if let Some(messages) = json.get("messages").and_then(|v| v.as_array()) {
        for msg in messages {
            let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("user");
            match role {
                "system" | "developer" => {
                    system_blocks.extend(extract_openai_content_blocks(msg.get("content")));
                }
                "user" => {
                    let blocks = extract_openai_content_blocks(msg.get("content"));
                    input_messages.push(UnifiedMessage::new(Role::User, blocks));
                }
                "assistant" => {
                    let mut blocks = Vec::new();
                    if let Some(reasoning) = msg
                        .get("reasoning_content")
                        .or_else(|| msg.get("reasoning"))
                        .and_then(|v| v.as_str())
                    {
                        if !reasoning.is_empty() {
                            blocks.push(ContentBlock::thinking(reasoning));
                        }
                    }
                    blocks.extend(extract_openai_content_blocks(msg.get("content")));
                    if let Some(tool_calls) = msg.get("tool_calls").and_then(|v| v.as_array()) {
                        for tc in tool_calls {
                            let id = tc
                                .get("id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            let func = tc.get("function").unwrap_or(tc);
                            let name = func
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("unknown")
                                .to_string();
                            let raw_args = func
                                .get("arguments")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string());
                            let arguments = raw_args
                                .as_deref()
                                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                .unwrap_or_else(|| {
                                    func.get("arguments").cloned().unwrap_or(json!({}))
                                });
                            blocks.push(ContentBlock::ToolCall {
                                id,
                                name,
                                arguments,
                                raw_arguments: raw_args,
                            });
                        }
                    }
                    input_messages.push(UnifiedMessage::new(Role::Assistant, blocks));
                }
                "tool" => {
                    let tool_call_id = msg
                        .get("tool_call_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let name = msg
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    let content = flatten_openai_content_to_string(msg.get("content"));
                    input_messages.push(UnifiedMessage::new(
                        Role::Tool,
                        vec![ContentBlock::ToolResult {
                            tool_call_id,
                            name,
                            content,
                            is_error: false,
                            cache_control: None,
                            truncated: None,
                        }],
                    ));
                }
                _ => {
                    let blocks = extract_openai_content_blocks(msg.get("content"));
                    input_messages.push(UnifiedMessage::new(Role::User, blocks));
                }
            }
        }
    }

    let tools = extract_openai_tools(json.get("tools"));
    let turn_index_hint = input_messages.len();

    Ok(ParsedRequest {
        provider: Provider::OpenAI,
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

fn parse_responses_request(json: &Value, is_compaction: bool) -> Result<ParsedRequest, AdapterError> {
    let model = json
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("gpt-4.1")
        .to_string();
    let is_streaming = json
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let mut system_blocks = Vec::new();
    if let Some(instructions) = json.get("instructions").and_then(|v| v.as_str()) {
        if !instructions.is_empty() {
            system_blocks.push(ContentBlock::text(instructions));
        }
    }

    let mut input_messages = Vec::new();
    if let Some(input) = json.get("input") {
        if let Some(text) = input.as_str() {
            input_messages.push(UnifiedMessage::text(Role::User, text));
        } else if let Some(items) = input.as_array() {
            for item in items {
                let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                match item_type {
                    "function_call" => {
                        let id = item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let name = item
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown")
                            .to_string();
                        let raw_args = item
                            .get("arguments")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string());
                        let arguments = raw_args
                            .as_deref()
                            .and_then(|s| serde_json::from_str(s).ok())
                            .unwrap_or(json!({}));
                        input_messages.push(UnifiedMessage::new(
                            Role::Assistant,
                            vec![ContentBlock::ToolCall {
                                id,
                                name,
                                arguments,
                                raw_arguments: raw_args,
                            }],
                        ));
                    }
                    "function_call_output" => {
                        let tool_call_id = item
                            .get("call_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let content = item
                            .get("output")
                            .map(|v| {
                                v.as_str()
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| v.to_string())
                            })
                            .unwrap_or_default();
                        input_messages.push(UnifiedMessage::new(
                            Role::Tool,
                            vec![ContentBlock::ToolResult {
                                tool_call_id,
                                name: None,
                                content,
                                is_error: false,
                                cache_control: None,
                                truncated: None,
                            }],
                        ));
                    }
                    "reasoning" => {
                        if let Some(summary) = item.get("summary").and_then(|v| v.as_array()) {
                            let text: String = summary
                                .iter()
                                .filter_map(|s| s.get("text").and_then(|v| v.as_str()))
                                .collect::<Vec<_>>()
                                .join("\n");
                            if !text.is_empty() {
                                input_messages.push(UnifiedMessage::new(
                                    Role::Assistant,
                                    vec![ContentBlock::thinking(text)],
                                ));
                            }
                        }
                    }
                    _ => {
                        let role = item.get("role").and_then(|v| v.as_str()).unwrap_or("user");
                        let blocks = extract_openai_content_blocks(item.get("content"));
                        match role {
                            "system" | "developer" => system_blocks.extend(blocks),
                            "assistant" => {
                                input_messages.push(UnifiedMessage::new(Role::Assistant, blocks))
                            }
                            _ => input_messages.push(UnifiedMessage::new(Role::User, blocks)),
                        }
                    }
                }
            }
        }
    }

    let tools = extract_openai_tools(json.get("tools"));
    let turn_index_hint = input_messages.len();

    Ok(ParsedRequest {
        provider: Provider::OpenAI,
        model,
        system_blocks,
        tools,
        tools_schema_tokens: 0,
        system_tokens: 0,
        input_messages,
        is_streaming,
        turn_index_hint,
        protocol_variant: Some(if is_compaction {
            "open_responses_compact".to_string()
        } else {
            "open_responses".to_string()
        }),
        is_compaction,
    })
}

fn extract_openai_content_blocks(content: Option<&Value>) -> Vec<ContentBlock> {
    let mut blocks = Vec::new();
    match content {
        Some(Value::String(s)) if !s.is_empty() => {
            blocks.push(ContentBlock::text(s.clone()));
        }
        Some(Value::Array(arr)) => {
            for part in arr {
                let ptype = part.get("type").and_then(|v| v.as_str()).unwrap_or("text");
                match ptype {
                    "text" | "input_text" | "output_text" => {
                        if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                            blocks.push(ContentBlock::text(t.to_string()));
                        }
                    }
                    "image_url" | "input_image" => {
                        let url = part
                            .get("image_url")
                            .and_then(|v| v.get("url").or(Some(v)))
                            .and_then(|v| v.as_str())
                            .or_else(|| part.get("url").and_then(|v| v.as_str()))
                            .unwrap_or("");
                        let is_base64 = url.starts_with("data:");
                        let media_type = if is_base64 {
                            url.strip_prefix("data:")
                                .and_then(|rest| rest.split(';').next())
                                .unwrap_or("image/png")
                                .to_string()
                        } else {
                            "image/url".to_string()
                        };
                        blocks.push(ContentBlock::Image {
                            media_type,
                            data: url.to_string(),
                            byte_size: url.len(),
                            is_base64,
                            blob_hash: None,
                        });
                    }
                    _ => {
                        if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                            blocks.push(ContentBlock::text(t.to_string()));
                        }
                    }
                }
            }
        }
        _ => {}
    }
    blocks
}

fn flatten_openai_content_to_string(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|p| p.get("text").and_then(|v| v.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

fn extract_openai_tools(tools_val: Option<&Value>) -> Vec<ToolDefinition> {
    let mut tools = Vec::new();
    if let Some(arr) = tools_val.and_then(|v| v.as_array()) {
        for t in arr {
            let func = t.get("function").unwrap_or(t);
            let name = func
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("unnamed_tool")
                .to_string();
            let description = func
                .get("description")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let input_schema = func
                .get("parameters")
                .or_else(|| func.get("input_schema"))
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
    tools
}

fn extract_openai_usage(usage: &Value) -> UnifiedUsage {
    // OpenAI Chat Completions: prompt_tokens already includes prompt_tokens_details.cached_tokens
    // OpenAI Responses API: input_tokens already includes input_tokens_details.cached_tokens
    let input_tokens = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let cached_input_tokens = usage
        .get("prompt_tokens_details")
        .or_else(|| usage.get("input_tokens_details"))
        .and_then(|d| d.get("cached_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let output_tokens = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let reasoning_tokens = usage
        .get("completion_tokens_details")
        .or_else(|| usage.get("output_tokens_details"))
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;

    UnifiedUsage {
        input_tokens,
        cached_input_tokens,
        cache_write_tokens: 0,
        output_tokens,
        reasoning_tokens,
    }
}

#[derive(Debug, Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

/// OpenAI Chat Completions SSE state machine (spec §3.2).
/// Maintains `BTreeMap<u32, PartialToolCall>` indexed by `delta.tool_calls[].index`.
pub struct OpenAiChatStreamParser {
    line_buf: String,
    model: Option<String>,
    text: String,
    thinking: String,
    tool_calls: BTreeMap<u32, PartialToolCall>,
    usage: UnifiedUsage,
    sse_event_count: u32,
    sse_events_preview: Vec<String>,
    error_message: Option<String>,
}

impl OpenAiChatStreamParser {
    pub fn new() -> Self {
        Self {
            line_buf: String::new(),
            model: None,
            text: String::new(),
            thinking: String::new(),
            tool_calls: BTreeMap::new(),
            usage: UnifiedUsage::default(),
            sse_event_count: 0,
            sse_events_preview: Vec::new(),
            error_message: None,
        }
    }

    fn process_line(&mut self, line: &str) -> Option<StreamDeltaChunk> {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(':') {
            return None;
        }
        let data = trimmed.strip_prefix("data:")?.trim();
        self.sse_event_count += 1;
        if self.sse_events_preview.len() < 40 {
            self.sse_events_preview
                .push(glint_protocol::truncate_utf8_preview(data, 400));
        }

        if data == "[DONE]" {
            return Some(StreamDeltaChunk {
                finished: true,
                ..Default::default()
            });
        }

        let val: Value = serde_json::from_str(data).ok()?;
        if let Some(err) = val.get("error") {
            self.error_message = Some(
                err.get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&err.to_string())
                    .to_string(),
            );
            return None;
        }

        if self.model.is_none() {
            if let Some(m) = val.get("model").and_then(|v| v.as_str()) {
                self.model = Some(m.to_string());
            }
        }
        if let Some(u) = val.get("usage").filter(|v| !v.is_null()) {
            self.usage = extract_openai_usage(u);
        }

        let mut chunk = StreamDeltaChunk::default();
        if let Some(delta) = val
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("delta"))
        {
            if let Some(reasoning) = delta
                .get("reasoning_content")
                .or_else(|| delta.get("reasoning"))
                .and_then(|v| v.as_str())
            {
                if !reasoning.is_empty() {
                    self.thinking.push_str(reasoning);
                    chunk.thinking_delta.push_str(reasoning);
                    chunk.has_content = true;
                }
            }
            if let Some(content) = delta.get("content").and_then(|v| v.as_str()) {
                if !content.is_empty() {
                    self.text.push_str(content);
                    chunk.text_delta.push_str(content);
                    chunk.has_content = true;
                }
            }
            if let Some(tcs) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                for tc in tcs {
                    let index = tc.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                    let entry = self.tool_calls.entry(index).or_default();
                    if let Some(id) = tc.get("id").and_then(|v| v.as_str()) {
                        if !id.is_empty() {
                            entry.id = id.to_string();
                        }
                    }
                    if let Some(func) = tc.get("function") {
                        if let Some(name) = func.get("name").and_then(|v| v.as_str()) {
                            if !name.is_empty() {
                                entry.name.push_str(name);
                                chunk.tool_call_name = Some(entry.name.clone());
                                chunk.has_content = true;
                            }
                        }
                        if let Some(args) = func.get("arguments").and_then(|v| v.as_str()) {
                            entry.arguments.push_str(args);
                            chunk.has_content = true;
                        }
                    }
                }
            }
        }

        if chunk.has_content || chunk.finished {
            Some(chunk)
        } else {
            None
        }
    }
}

impl Default for OpenAiChatStreamParser {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamParser for OpenAiChatStreamParser {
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

        let mut blocks = Vec::new();
        if !self.thinking.is_empty() {
            blocks.push(ContentBlock::thinking(self.thinking));
        }
        if !self.text.is_empty() {
            blocks.push(ContentBlock::text(self.text));
        }
        for (idx, tc) in self.tool_calls {
            let id = if tc.id.is_empty() {
                format!("call_{idx}")
            } else {
                tc.id
            };
            let arguments = serde_json::from_str::<Value>(&tc.arguments)
                .unwrap_or_else(|_| json!({ "_raw": tc.arguments }));
            blocks.push(ContentBlock::ToolCall {
                id,
                name: tc.name,
                arguments,
                raw_arguments: Some(tc.arguments),
            });
        }

        StreamFinished {
            model: self.model,
            output_message: UnifiedMessage::new(Role::Assistant, blocks),
            usage: self.usage,
            sse_event_count: self.sse_event_count,
            sse_events_preview: self.sse_events_preview,
            error_message: self.error_message,
            assistant_phase: None,
            item_statuses: Vec::new(),
            compaction_before_tokens: None,
        }
    }
}

/// Open Responses v2 / OpenAI Responses API (`/v1/responses`, SSE & WebSocket) parser.
/// Tracks `Item` state machines (`in_progress` / `completed` / `failed`), assistant `phase`, and compaction metrics.
pub struct OpenAiResponsesStreamParser {
    line_buf: String,
    model: Option<String>,
    text: String,
    thinking: String,
    tool_calls: BTreeMap<String, PartialToolCall>,
    item_statuses: BTreeMap<String, glint_protocol::ResponseItemStatus>,
    assistant_phase: Option<String>,
    usage: UnifiedUsage,
    sse_event_count: u32,
    sse_events_preview: Vec<String>,
    error_message: Option<String>,
}

impl OpenAiResponsesStreamParser {
    pub fn new() -> Self {
        Self {
            line_buf: String::new(),
            model: None,
            text: String::new(),
            thinking: String::new(),
            tool_calls: BTreeMap::new(),
            item_statuses: BTreeMap::new(),
            assistant_phase: None,
            usage: UnifiedUsage::default(),
            sse_event_count: 0,
            sse_events_preview: Vec::new(),
            error_message: None,
        }
    }

    /// Process either an SSE `data: {...}` line OR a raw WebSocket JSON text frame (Open Responses v2).
    pub fn process_json_frame(&mut self, data: &str) -> Option<StreamDeltaChunk> {
        let data = data.trim();
        if data == "[DONE]" {
            return Some(StreamDeltaChunk {
                finished: true,
                ..Default::default()
            });
        }
        self.sse_event_count += 1;
        if self.sse_events_preview.len() < 40 {
            self.sse_events_preview
                .push(glint_protocol::truncate_utf8_preview(data, 400));
        }

        let val: Value = serde_json::from_str(data).ok()?;
        let ev_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let mut chunk = StreamDeltaChunk::default();

        match ev_type {
            "response.created" | "response.completed" => {
                if let Some(resp) = val.get("response") {
                    if let Some(m) = resp.get("model").and_then(|v| v.as_str()) {
                        self.model = Some(m.to_string());
                    }
                    if let Some(u) = resp.get("usage") {
                        self.usage = extract_openai_usage(u);
                    }
                }
                if ev_type == "response.completed" {
                    chunk.finished = true;
                }
            }
            "response.output_text.delta" => {
                if let Some(d) = val.get("delta").and_then(|v| v.as_str()) {
                    self.text.push_str(d);
                    chunk.text_delta.push_str(d);
                    chunk.has_content = true;
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning.delta" => {
                if let Some(d) = val.get("delta").and_then(|v| v.as_str()) {
                    self.thinking.push_str(d);
                    chunk.thinking_delta.push_str(d);
                    chunk.has_content = true;
                }
            }
            "response.output_item.added" | "response.output_item.done" => {
                if let Some(item) = val.get("item") {
                    let item_id = item
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("item_0")
                        .to_string();
                    let item_type = item
                        .get("type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("message")
                        .to_string();
                    let status = item
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or(if ev_type.ends_with(".done") {
                            "completed"
                        } else {
                            "in_progress"
                        })
                        .to_string();
                    let phase = item
                        .get("phase")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    if phase.is_some() {
                        self.assistant_phase = phase.clone();
                    }
                    self.item_statuses.insert(
                        item_id.clone(),
                        glint_protocol::ResponseItemStatus {
                            id: item_id.clone(),
                            item_type: item_type.clone(),
                            status,
                            phase,
                        },
                    );

                    if item_type == "function_call" && ev_type == "response.output_item.added" {
                        let call_id = item
                            .get("call_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or(&item_id)
                            .to_string();
                        let name = item
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown")
                            .to_string();
                        self.tool_calls.insert(
                            item_id,
                            PartialToolCall {
                                id: call_id,
                                name: name.clone(),
                                arguments: String::new(),
                            },
                        );
                        chunk.tool_call_name = Some(name);
                        chunk.has_content = true;
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let item_id = val
                    .get("item_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("fc_0")
                    .to_string();
                if let Some(d) = val.get("delta").and_then(|v| v.as_str()) {
                    self.tool_calls.entry(item_id).or_default().arguments.push_str(d);
                    chunk.has_content = true;
                }
            }
            "error" | "response.failed" => {
                self.error_message = Some(val.to_string());
            }
            _ => {}
        }

        if chunk.has_content || chunk.finished {
            Some(chunk)
        } else {
            None
        }
    }

    fn process_line(&mut self, line: &str) -> Option<StreamDeltaChunk> {
        let trimmed = line.trim();
        let data = trimmed.strip_prefix("data:").map(|s| s.trim()).unwrap_or(trimmed);
        if data.is_empty() || data.starts_with("event:") || data.starts_with(':') {
            return None;
        }
        self.process_json_frame(data)
    }
}

impl Default for OpenAiResponsesStreamParser {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamParser for OpenAiResponsesStreamParser {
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
        let mut blocks = Vec::new();
        if !self.thinking.is_empty() {
            blocks.push(ContentBlock::thinking(self.thinking));
        }
        if !self.text.is_empty() {
            blocks.push(ContentBlock::text(self.text));
        }
        for (_, tc) in self.tool_calls {
            let arguments = serde_json::from_str::<Value>(&tc.arguments)
                .unwrap_or_else(|_| json!({ "_raw": tc.arguments }));
            blocks.push(ContentBlock::ToolCall {
                id: tc.id,
                name: tc.name,
                arguments,
                raw_arguments: Some(tc.arguments),
            });
        }
        StreamFinished {
            model: self.model,
            output_message: UnifiedMessage::new(Role::Assistant, blocks),
            usage: self.usage,
            sse_event_count: self.sse_event_count,
            sse_events_preview: self.sse_events_preview,
            error_message: self.error_message,
            assistant_phase: self.assistant_phase,
            item_statuses: self.item_statuses.into_values().collect(),
            compaction_before_tokens: None,
        }
    }
}

/// Parse non-streaming OpenAI Chat Completions or Open Responses v2 (`/v1/responses` & `/v1/responses/compact`) JSON body.
pub fn parse_non_streaming_response(
    json: &Value,
    path: &str,
) -> Result<StreamFinished, AdapterError> {
    if let Some(err) = json.get("error") {
        let msg = err
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or(&err.to_string())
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
    let usage = json
        .get("usage")
        .map(extract_openai_usage)
        .unwrap_or_default();

    let mut blocks = Vec::new();
    let mut item_statuses = Vec::new();
    let mut assistant_phase = None;
    let mut compaction_before_tokens = None;

    if path.contains("/responses") {
        if path.contains("/responses/compact") {
            compaction_before_tokens = json
                .get("usage")
                .and_then(|u| u.get("input_tokens"))
                .and_then(|v| v.as_u64())
                .map(|n| n as u32);
        }
        if let Some(output) = json.get("output").and_then(|v| v.as_array()) {
            for item in output {
                let itype = item.get("type").and_then(|v| v.as_str()).unwrap_or("message");
                let iid = item.get("id").and_then(|v| v.as_str()).unwrap_or("item").to_string();
                let istatus = item.get("status").and_then(|v| v.as_str()).unwrap_or("completed").to_string();
                let phase = item.get("phase").and_then(|v| v.as_str()).map(|s| s.to_string());
                if phase.is_some() {
                    assistant_phase = phase.clone();
                }
                item_statuses.push(glint_protocol::ResponseItemStatus {
                    id: iid,
                    item_type: itype.to_string(),
                    status: istatus,
                    phase,
                });

                match itype {
                    "reasoning" => {
                        if let Some(summary) = item.get("summary").and_then(|v| v.as_array()) {
                            let t: String = summary
                                .iter()
                                .filter_map(|s| s.get("text").and_then(|v| v.as_str()))
                                .collect::<Vec<_>>()
                                .join("\n");
                            if !t.is_empty() {
                                blocks.push(ContentBlock::thinking(t));
                            }
                        }
                    }
                    "compaction" => {
                        let summary = item
                            .get("encrypted_content")
                            .or_else(|| item.get("summary"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("[Compacted Open Responses state]");
                        blocks.push(ContentBlock::text(format!(
                            "[Open Responses Compaction] {}",
                            glint_protocol::truncate_utf8_preview(summary, 320)
                        )));
                    }
                    "function_call" => {
                        let id = item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        let name = item
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown")
                            .to_string();
                        let raw = item
                            .get("arguments")
                            .and_then(|v| v.as_str())
                            .unwrap_or("{}")
                            .to_string();
                        let arguments = serde_json::from_str(&raw).unwrap_or(json!({}));
                        blocks.push(ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                            raw_arguments: Some(raw),
                        });
                    }
                    _ => {
                        blocks.extend(extract_openai_content_blocks(item.get("content")));
                    }
                }
            }
        }
    } else if let Some(msg) = json
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
    {
        if let Some(reasoning) = msg
            .get("reasoning_content")
            .or_else(|| msg.get("reasoning"))
            .and_then(|v| v.as_str())
        {
            if !reasoning.is_empty() {
                blocks.push(ContentBlock::thinking(reasoning));
            }
        }
        blocks.extend(extract_openai_content_blocks(msg.get("content")));
        if let Some(tcs) = msg.get("tool_calls").and_then(|v| v.as_array()) {
            for tc in tcs {
                let id = tc
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let func = tc.get("function").unwrap_or(tc);
                let name = func
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
                    .to_string();
                let raw = func
                    .get("arguments")
                    .and_then(|v| v.as_str())
                    .unwrap_or("{}")
                    .to_string();
                let arguments = serde_json::from_str(&raw).unwrap_or(json!({}));
                blocks.push(ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                    raw_arguments: Some(raw),
                });
            }
        }
    }

    Ok(StreamFinished {
        model,
        output_message: UnifiedMessage::new(Role::Assistant, blocks),
        usage,
        sse_event_count: 0,
        sse_events_preview: vec![],
        error_message: None,
        assistant_phase,
        item_statuses,
        compaction_before_tokens,
    })
}

/// Serialize normalized turn into an OpenAI Chat Completions JSON request body for replay.
pub fn serialize_request(
    model: &str,
    system_blocks: &[ContentBlock],
    tools: &[ToolDefinition],
    messages: &[&UnifiedMessage],
    max_tokens: Option<u32>,
    temperature: Option<f64>,
    stream: bool,
) -> Value {
    let mut out_messages = Vec::new();
    let system_text: String = system_blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    if !system_text.is_empty() {
        out_messages.push(json!({ "role": "system", "content": system_text }));
    }

    for msg in messages {
        // Handle Anthropic/Gemini style ToolResult blocks embedded inside User messages
        let has_tool_results = msg
            .blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }));
        if msg.role == Role::Tool || has_tool_results {
            let mut non_tool_text = Vec::new();
            for b in &msg.blocks {
                match b {
                    ContentBlock::ToolResult {
                        tool_call_id,
                        content,
                        ..
                    } => {
                        out_messages.push(json!({
                            "role": "tool",
                            "tool_call_id": tool_call_id,
                            "content": content,
                        }));
                    }
                    ContentBlock::Text { text, .. } if !text.is_empty() => {
                        non_tool_text.push(text.as_str());
                    }
                    _ => {}
                }
            }
            if !non_tool_text.is_empty() {
                out_messages.push(json!({
                    "role": "user",
                    "content": non_tool_text.join("\n"),
                }));
            }
            continue;
        }

        match msg.role {
            Role::User => {
                let text = msg.combined_text();
                out_messages.push(json!({ "role": "user", "content": text }));
            }
            Role::Assistant => {
                let text = msg.combined_text();
                let tool_calls: Vec<Value> = msg
                    .blocks
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                            ..
                        } => Some(json!({
                            "id": id,
                            "type": "function",
                            "function": {
                                "name": name,
                                "arguments": serde_json::to_string(arguments).unwrap_or_else(|_| "{}".into()),
                            }
                        })),
                        _ => None,
                    })
                    .collect();

                let mut obj = json!({
                    "role": "assistant",
                    "content": if text.is_empty() && !tool_calls.is_empty() { Value::Null } else { Value::String(text) },
                });
                if !tool_calls.is_empty() {
                    obj["tool_calls"] = Value::Array(tool_calls);
                }
                out_messages.push(obj);
            }
            Role::Tool => {}
        }
    }

    let mut body = json!({
        "model": model,
        "messages": out_messages,
        "stream": stream,
    });
    if stream {
        body["stream_options"] = json!({ "include_usage": true });
    }
    if !tools.is_empty() {
        let oa_tools: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description.as_deref().unwrap_or(""),
                        "parameters": t.input_schema,
                    }
                })
            })
            .collect();
        body["tools"] = Value::Array(oa_tools);
    }
    if let Some(mt) = max_tokens {
        body["max_tokens"] = json!(mt);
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
    fn test_openai_sse_tool_call_fragment_assembly_and_cached_usage() {
        let mut parser = Box::new(OpenAiChatStreamParser::new());
        let sse = concat!(
            "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-4o\",\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"Let me check \"}}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-4o\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_abc\",\"type\":\"function\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-4o\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"README.md\\\"}\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"model\":\"gpt-4o\",\"choices\":[],\"usage\":{\"prompt_tokens\":2000,\"prompt_tokens_details\":{\"cached_tokens\":1500},\"completion_tokens\":120,\"completion_tokens_details\":{\"reasoning_tokens\":20}}}\n\n",
            "data: [DONE]\n\n"
        );
        let chunks = parser.feed(sse.as_bytes());
        assert!(chunks.iter().any(|c| c.text_delta == "Let me check "));
        assert!(chunks.iter().any(|c| c.finished));

        let finished = parser.finish();
        assert_eq!(finished.model.as_deref(), Some("gpt-4o"));
        assert_eq!(finished.usage.input_tokens, 2000);
        assert_eq!(finished.usage.cached_input_tokens, 1500);
        assert_eq!(finished.usage.uncached_input_tokens(), 500);
        assert_eq!(finished.usage.output_tokens, 120);
        assert_eq!(finished.usage.reasoning_tokens, 20);
        assert_eq!(finished.output_message.blocks.len(), 2);
        match &finished.output_message.blocks[1] {
            ContentBlock::ToolCall {
                id,
                name,
                arguments,
                ..
            } => {
                assert_eq!(id, "call_abc");
                assert_eq!(name, "read_file");
                assert_eq!(arguments["path"], "README.md");
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn test_open_responses_v2_ws_frames_phase_item_statuses_and_compact() {
        let mut parser = Box::new(OpenAiResponsesStreamParser::new());
        // Feed raw JSON frames as received over Open Responses v2 WebSocket (without `data:` prefix)
        parser.process_json_frame(
            r#"{"type":"response.created","response":{"model":"gpt-4.1"}}"#,
        );
        parser.process_json_frame(
            r#"{"type":"response.output_item.added","item":{"id":"msg_1","type":"message","status":"in_progress","phase":"final_answer"}}"#,
        );
        parser.process_json_frame(
            r#"{"type":"response.output_text.delta","delta":"Open Responses v2 ok"}"#,
        );
        parser.process_json_frame(
            r#"{"type":"response.output_item.done","item":{"id":"msg_1","type":"message","status":"completed","phase":"final_answer"}}"#,
        );
        parser.process_json_frame(
            r#"{"type":"response.completed","response":{"model":"gpt-4.1","usage":{"input_tokens":800,"input_tokens_details":{"cached_tokens":500},"output_tokens":20}}}"#,
        );
        let finished = parser.finish();
        assert_eq!(finished.assistant_phase.as_deref(), Some("final_answer"));
        assert_eq!(finished.item_statuses.len(), 1);
        assert_eq!(finished.item_statuses[0].status, "completed");
        assert_eq!(finished.output_message.combined_text(), "Open Responses v2 ok");

        // Compact endpoint parsing
        let req = parse_request(
            &json!({"model": "gpt-4.1", "input": "summarize prior 50k context"}),
            "/v1/responses/compact",
        )
        .unwrap();
        assert!(req.is_compaction);
        assert_eq!(req.protocol_variant.as_deref(), Some("open_responses_compact"));
    }
}
