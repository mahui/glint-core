use crate::{AdapterError, ParsedRequest, StreamDeltaChunk, StreamFinished, StreamParser};
use glint_protocol::{
    ContentBlock, Provider, Role, ToolDefinition, UnifiedMessage, UnifiedUsage,
};
use serde_json::{json, Value};

/// Parse Ollama `/api/chat` or `/api/generate` request body.
pub fn parse_request(json: &Value) -> Result<ParsedRequest, AdapterError> {
    let model = json
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("llama3.2")
        .to_string();
    let is_streaming = json.get("stream").and_then(|v| v.as_bool()).unwrap_or(true);

    let mut system_blocks = Vec::new();
    let mut input_messages = Vec::new();

    if let Some(sys) = json.get("system").and_then(|v| v.as_str()) {
        if !sys.is_empty() {
            system_blocks.push(ContentBlock::text(sys.to_string()));
        }
    }
    if let Some(prompt) = json.get("prompt").and_then(|v| v.as_str()) {
        if !prompt.is_empty() {
            input_messages.push(UnifiedMessage::text(Role::User, prompt));
        }
    }

    if let Some(messages) = json.get("messages").and_then(|v| v.as_array()) {
        for (idx, msg) in messages.iter().enumerate() {
            let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("user");
            let content = msg.get("content").and_then(|v| v.as_str()).unwrap_or("");
            match role {
                "system" => {
                    if !content.is_empty() {
                        system_blocks.push(ContentBlock::text(content.to_string()));
                    }
                }
                "tool" => {
                    let tool_call_id = msg
                        .get("tool_call_id")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| format!("ollama_tc_{idx}"));
                    let name = msg
                        .get("tool_name")
                        .or_else(|| msg.get("name"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    input_messages.push(UnifiedMessage::new(
                        Role::Tool,
                        vec![ContentBlock::ToolResult {
                            tool_call_id,
                            name,
                            content: content.to_string(),
                            is_error: false,
                            cache_control: None,
                            truncated: None,
                        }],
                    ));
                }
                "assistant" => {
                    let mut blocks = Vec::new();
                    if let Some(thinking) = msg.get("thinking").and_then(|v| v.as_str()) {
                        if !thinking.is_empty() {
                            blocks.push(ContentBlock::thinking(thinking.to_string()));
                        }
                    }
                    let (think_part, text_part) = split_think_tags(content);
                    if !think_part.is_empty() {
                        blocks.push(ContentBlock::thinking(think_part));
                    }
                    if !text_part.is_empty() {
                        blocks.push(ContentBlock::text(text_part));
                    }
                    if let Some(tcs) = msg.get("tool_calls").and_then(|v| v.as_array()) {
                        for (cidx, tc) in tcs.iter().enumerate() {
                            let func = tc.get("function").unwrap_or(tc);
                            let name = func
                                .get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("unknown")
                                .to_string();
                            let id = tc
                                .get("id")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| format!("ollama_tc_{idx}_{cidx}_{name}"));
                            let arguments = func.get("arguments").cloned().unwrap_or(json!({}));
                            blocks.push(ContentBlock::ToolCall {
                                id,
                                name,
                                arguments,
                                raw_arguments: None,
                            });
                        }
                    }
                    input_messages.push(UnifiedMessage::new(Role::Assistant, blocks));
                }
                _ => {
                    let mut blocks = Vec::new();
                    if !content.is_empty() {
                        blocks.push(ContentBlock::text(content.to_string()));
                    }
                    if let Some(imgs) = msg.get("images").and_then(|v| v.as_array()) {
                        for img in imgs {
                            if let Some(b64) = img.as_str() {
                                blocks.push(ContentBlock::Image {
                                    media_type: "image/png".to_string(),
                                    data: b64.to_string(),
                                    byte_size: b64.len(),
                                    is_base64: true,
                                    blob_hash: None,
                                });
                            }
                        }
                    }
                    input_messages.push(UnifiedMessage::new(Role::User, blocks));
                }
            }
        }
    }

    let mut tools = Vec::new();
    if let Some(arr) = json.get("tools").and_then(|v| v.as_array()) {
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
        provider: Provider::Ollama,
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

/// Split `<think>...</think>` blocks commonly emitted by DeepSeek-R1 / Qwen on Ollama.
pub fn split_think_tags(raw: &str) -> (String, String) {
    if let Some(start) = raw.find("<think>") {
        let after_start = &raw[start + "<think>".len()..];
        if let Some(end) = after_start.find("</think>") {
            let think = after_start[..end].trim().to_string();
            let mut rest = String::new();
            rest.push_str(&raw[..start]);
            rest.push_str(&after_start[end + "</think>".len()..]);
            return (think, rest.trim().to_string());
        }
    }
    (String::new(), raw.to_string())
}

/// Ollama NDJSON line-by-line streaming parser (spec §3.2).
/// Handles `message.thinking`, `<think>...</think>` tags, `tool_calls`, and final `done: true` token stats.
pub struct OllamaStreamParser {
    line_buf: String,
    model: Option<String>,
    raw_content: String,
    explicit_thinking: String,
    in_think_tag: bool,
    tool_calls: Vec<ContentBlock>,
    usage: UnifiedUsage,
    sse_event_count: u32,
    sse_events_preview: Vec<String>,
    error_message: Option<String>,
}

impl OllamaStreamParser {
    pub fn new() -> Self {
        Self {
            line_buf: String::new(),
            model: None,
            raw_content: String::new(),
            explicit_thinking: String::new(),
            in_think_tag: false,
            tool_calls: Vec::new(),
            usage: UnifiedUsage::default(),
            sse_event_count: 0,
            sse_events_preview: Vec::new(),
            error_message: None,
        }
    }

    fn process_line(&mut self, line: &str) -> Option<StreamDeltaChunk> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let val: Value = serde_json::from_str(trimmed).ok()?;
        self.sse_event_count += 1;
        if self.sse_events_preview.len() < 40 {
            self.sse_events_preview
                .push(glint_protocol::truncate_utf8_preview(trimmed, 400));
        }

        if let Some(err) = val.get("error").and_then(|v| v.as_str()) {
            self.error_message = Some(err.to_string());
            return None;
        }
        if self.model.is_none() {
            if let Some(m) = val.get("model").and_then(|v| v.as_str()) {
                self.model = Some(m.to_string());
            }
        }

        let mut chunk = StreamDeltaChunk::default();
        if let Some(msg) = val.get("message") {
            if let Some(t) = msg.get("thinking").and_then(|v| v.as_str()) {
                if !t.is_empty() {
                    self.explicit_thinking.push_str(t);
                    chunk.thinking_delta.push_str(t);
                    chunk.has_content = true;
                }
            }
            if let Some(c) = msg.get("content").and_then(|v| v.as_str()) {
                if !c.is_empty() {
                    self.raw_content.push_str(c);
                    if c.contains("<think>") {
                        self.in_think_tag = true;
                    }
                    if self.in_think_tag {
                        let cleaned = c.replace("<think>", "").replace("</think>", "");
                        if !cleaned.is_empty() {
                            chunk.thinking_delta.push_str(&cleaned);
                            chunk.has_content = true;
                        }
                    } else {
                        chunk.text_delta.push_str(c);
                        chunk.has_content = true;
                    }
                    if c.contains("</think>") {
                        self.in_think_tag = false;
                    }
                }
            }
            if let Some(tcs) = msg.get("tool_calls").and_then(|v| v.as_array()) {
                for (cidx, tc) in tcs.iter().enumerate() {
                    let func = tc.get("function").unwrap_or(tc);
                    let name = func
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown")
                        .to_string();
                    let id = tc
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| format!("ollama_tc_{cidx}_{name}"));
                    let arguments = func.get("arguments").cloned().unwrap_or(json!({}));
                    self.tool_calls.push(ContentBlock::ToolCall {
                        id,
                        name: name.clone(),
                        arguments,
                        raw_arguments: None,
                    });
                    chunk.tool_call_name = Some(name);
                    chunk.has_content = true;
                }
            }
        } else if let Some(resp) = val.get("response").and_then(|v| v.as_str()) {
            if !resp.is_empty() {
                self.raw_content.push_str(resp);
                chunk.text_delta.push_str(resp);
                chunk.has_content = true;
            }
        }

        if val.get("done").and_then(|v| v.as_bool()) == Some(true) {
            let prompt_eval = val
                .get("prompt_eval_count")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;
            let eval_count = val
                .get("eval_count")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;
            self.usage = UnifiedUsage {
                input_tokens: prompt_eval,
                cached_input_tokens: 0,
                cache_write_tokens: 0,
                output_tokens: eval_count,
                reasoning_tokens: 0,
            };
            chunk.finished = true;
        }

        if chunk.has_content || chunk.finished {
            Some(chunk)
        } else {
            None
        }
    }
}

impl Default for OllamaStreamParser {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamParser for OllamaStreamParser {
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

        let (tag_think, clean_text) = split_think_tags(&self.raw_content);
        let full_thinking = if !self.explicit_thinking.is_empty() && !tag_think.is_empty() {
            format!("{}\n{}", self.explicit_thinking, tag_think)
        } else if !self.explicit_thinking.is_empty() {
            self.explicit_thinking
        } else {
            tag_think
        };

        let mut blocks = Vec::new();
        if !full_thinking.is_empty() {
            self.usage.reasoning_tokens = crate::tokens::count_tokens(&full_thinking);
            blocks.push(ContentBlock::thinking(full_thinking));
        }
        if !clean_text.is_empty() {
            blocks.push(ContentBlock::text(clean_text));
        }
        blocks.extend(self.tool_calls);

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

/// Parse non-streaming Ollama `/api/chat` JSON response.
pub fn parse_non_streaming_response(json: &Value) -> Result<StreamFinished, AdapterError> {
    let mut parser = Box::new(OllamaStreamParser::new());
    let line = serde_json::to_string(json)?;
    parser.process_line(&line);
    Ok(parser.finish())
}

/// Serialize normalized turn into an Ollama `/api/chat` JSON request for replay.
pub fn serialize_request(
    model: &str,
    system_blocks: &[ContentBlock],
    tools: &[ToolDefinition],
    messages: &[&UnifiedMessage],
    temperature: Option<f64>,
    stream: bool,
) -> Value {
    let mut out_messages = Vec::new();
    let sys_text: String = system_blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    if !sys_text.is_empty() {
        out_messages.push(json!({ "role": "system", "content": sys_text }));
    }

    for msg in messages {
        let has_tool_results = msg
            .blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }));
        if msg.role == Role::Tool || has_tool_results {
            for b in &msg.blocks {
                if let ContentBlock::ToolResult { content, .. } = b {
                    out_messages.push(json!({ "role": "tool", "content": content }));
                }
            }
            continue;
        }
        match msg.role {
            Role::User => out_messages.push(json!({ "role": "user", "content": msg.combined_text() })),
            Role::Assistant => {
                let mut obj = json!({ "role": "assistant", "content": msg.combined_text() });
                let tcs: Vec<Value> = msg
                    .blocks
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::ToolCall {
                            name, arguments, ..
                        } => Some(json!({
                            "function": {
                                "name": name,
                                "arguments": arguments,
                            }
                        })),
                        _ => None,
                    })
                    .collect();
                if !tcs.is_empty() {
                    obj["tool_calls"] = Value::Array(tcs);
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
    if !tools.is_empty() {
        let ollama_tools: Vec<Value> = tools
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
        body["tools"] = Value::Array(ollama_tools);
    }
    if let Some(temp) = temperature {
        body["options"] = json!({ "temperature": temp });
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ollama_ndjson_with_think_tags_and_done_usage() {
        let mut parser = Box::new(OllamaStreamParser::new());
        let ndjson = concat!(
            "{\"model\":\"deepseek-r1:8b\",\"message\":{\"role\":\"assistant\",\"content\":\"<think>Step 1\"},\"done\":false}\n",
            "{\"model\":\"deepseek-r1:8b\",\"message\":{\"role\":\"assistant\",\"content\":\" done</think>Final answer.\"},\"done\":false}\n",
            "{\"model\":\"deepseek-r1:8b\",\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true,\"prompt_eval_count\":640,\"eval_count\":95}\n"
        );
        let chunks = parser.feed(ndjson.as_bytes());
        assert!(chunks.iter().any(|c| c.finished));

        let finished = parser.finish();
        assert_eq!(finished.usage.input_tokens, 640);
        assert_eq!(finished.usage.output_tokens, 95);
        assert_eq!(finished.output_message.blocks.len(), 2);
        match &finished.output_message.blocks[0] {
            ContentBlock::Thinking { thinking, .. } => assert_eq!(thinking, "Step 1 done"),
            other => panic!("expected Thinking, got {other:?}"),
        }
        match &finished.output_message.blocks[1] {
            ContentBlock::Text { text, .. } => assert_eq!(text, "Final answer."),
            other => panic!("expected Text, got {other:?}"),
        }
    }
}
