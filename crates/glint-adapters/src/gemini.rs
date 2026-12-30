use crate::{AdapterError, ParsedRequest, StreamDeltaChunk, StreamFinished, StreamParser};
use glint_protocol::{
    ContentBlock, Provider, Role, ToolDefinition, UnifiedMessage, UnifiedUsage,
};
use serde_json::{json, Value};

/// Deterministic pseudo-ID generator for Gemini `functionCall` lacking an `id` (spec §3.2).
pub fn gemini_deterministic_tool_id(turn_idx: usize, call_idx: usize, name: &str) -> String {
    format!("gemini_tc_{turn_idx}_{call_idx}_{name}")
}

/// Extract model name from Gemini URL path like `/v1beta/models/gemini-2.5-pro:streamGenerateContent`.
fn extract_model_from_path(path: &str) -> String {
    if let Some(idx) = path.find("/models/") {
        let rest = &path[idx + "/models/".len()..];
        let model = rest
            .split(':')
            .next()
            .unwrap_or(rest)
            .split('?')
            .next()
            .unwrap_or(rest);
        if !model.is_empty() {
            return model.to_string();
        }
    }
    "gemini-2.5-flash".to_string()
}

/// Parse Gemini `generateContent` / `streamGenerateContent` request body.
pub fn parse_request(json: &Value, path: &str) -> Result<ParsedRequest, AdapterError> {
    let model = json
        .get("model")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| extract_model_from_path(path));
    let is_streaming = path.to_ascii_lowercase().contains("streamgeneratecontent");

    let mut system_blocks = Vec::new();
    if let Some(sys) = json
        .get("systemInstruction")
        .or_else(|| json.get("system_instruction"))
    {
        if let Some(parts) = sys.get("parts").and_then(|v| v.as_array()) {
            for p in parts {
                if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                    system_blocks.push(ContentBlock::text(t.to_string()));
                }
            }
        }
    }

    let mut input_messages = Vec::new();
    // Track last emitted call IDs per function name so functionResponse without id links cleanly
    let mut last_call_ids: Vec<(String, String)> = Vec::new();

    if let Some(contents) = json.get("contents").and_then(|v| v.as_array()) {
        for (turn_idx, item) in contents.iter().enumerate() {
            let role = match item.get("role").and_then(|v| v.as_str()).unwrap_or("user") {
                "model" | "assistant" => Role::Assistant,
                _ => Role::User,
            };
            let mut blocks = Vec::new();
            let mut call_idx = 0usize;
            if let Some(parts) = item.get("parts").and_then(|v| v.as_array()) {
                for p in parts {
                    let is_thought = p.get("thought").and_then(|v| v.as_bool()).unwrap_or(false);
                    if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                        if is_thought {
                            blocks.push(ContentBlock::thinking(t.to_string()));
                        } else if !t.is_empty() {
                            blocks.push(ContentBlock::text(t.to_string()));
                        }
                    } else if let Some(fc) = p.get("functionCall").or_else(|| p.get("function_call"))
                    {
                        let name = fc
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown")
                            .to_string();
                        let id = fc
                            .get("id")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| {
                                gemini_deterministic_tool_id(turn_idx, call_idx, &name)
                            });
                        call_idx += 1;
                        last_call_ids.push((name.clone(), id.clone()));
                        let arguments = fc.get("args").cloned().unwrap_or(json!({}));
                        blocks.push(ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                            raw_arguments: None,
                        });
                    } else if let Some(fr) =
                        p.get("functionResponse").or_else(|| p.get("function_response"))
                    {
                        let name = fr
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown")
                            .to_string();
                        let tool_call_id = fr
                            .get("id")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(|s| s.to_string())
                            .or_else(|| {
                                last_call_ids
                                    .iter()
                                    .rev()
                                    .find(|(n, _)| n == &name)
                                    .map(|(_, id)| id.clone())
                            })
                            .unwrap_or_else(|| {
                                gemini_deterministic_tool_id(turn_idx.saturating_sub(1), 0, &name)
                            });
                        let resp_val = fr.get("response").cloned().unwrap_or(json!({}));
                        let content = serde_json::to_string(&resp_val).unwrap_or_default();
                        blocks.push(ContentBlock::ToolResult {
                            tool_call_id,
                            name: Some(name),
                            content,
                            is_error: false,
                            cache_control: None,
                            truncated: None,
                        });
                    } else if let Some(inline) =
                        p.get("inlineData").or_else(|| p.get("inline_data"))
                    {
                        let media_type = inline
                            .get("mimeType")
                            .or_else(|| inline.get("mime_type"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("image/png")
                            .to_string();
                        let data = inline
                            .get("data")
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
                }
            }
            input_messages.push(UnifiedMessage::new(role, blocks));
        }
    }

    let mut tools = Vec::new();
    if let Some(tool_groups) = json.get("tools").and_then(|v| v.as_array()) {
        for group in tool_groups {
            if let Some(decls) = group
                .get("functionDeclarations")
                .or_else(|| group.get("function_declarations"))
                .and_then(|v| v.as_array())
            {
                for d in decls {
                    let name = d
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unnamed_tool")
                        .to_string();
                    let description = d
                        .get("description")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    let input_schema = d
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
        }
    }

    let turn_index_hint = input_messages.len();
    Ok(ParsedRequest {
        provider: Provider::Gemini,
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

fn extract_gemini_usage(u: &Value) -> UnifiedUsage {
    // Gemini `promptTokenCount` ALREADY includes `cachedContentTokenCount` (spec §3.2)
    let input_tokens = u
        .get("promptTokenCount")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let cached_input_tokens = u
        .get("cachedContentTokenCount")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let candidates = u
        .get("candidatesTokenCount")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let reasoning_tokens = u
        .get("thoughtsTokenCount")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;

    UnifiedUsage {
        input_tokens,
        cached_input_tokens,
        cache_write_tokens: 0,
        output_tokens: candidates.saturating_add(reasoning_tokens),
        reasoning_tokens,
    }
}

/// Gemini `streamGenerateContent?alt=sse` streaming parser.
pub struct GeminiStreamParser {
    line_buf: String,
    turn_index_hint: usize,
    call_idx: usize,
    model: Option<String>,
    text: String,
    thinking: String,
    tool_calls: Vec<ContentBlock>,
    usage: UnifiedUsage,
    sse_event_count: u32,
    sse_events_preview: Vec<String>,
    error_message: Option<String>,
}

impl GeminiStreamParser {
    pub fn new(turn_index_hint: usize) -> Self {
        Self {
            line_buf: String::new(),
            turn_index_hint,
            call_idx: 0,
            model: None,
            text: String::new(),
            thinking: String::new(),
            tool_calls: Vec::new(),
            usage: UnifiedUsage::default(),
            sse_event_count: 0,
            sse_events_preview: Vec::new(),
            error_message: None,
        }
    }

    fn process_payload(&mut self, val: &Value) -> Option<StreamDeltaChunk> {
        if let Some(err) = val.get("error") {
            self.error_message = Some(
                err.get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&err.to_string())
                    .to_string(),
            );
            return None;
        }
        if let Some(m) = val.get("modelVersion").and_then(|v| v.as_str()) {
            self.model = Some(m.to_string());
        }
        if let Some(u) = val.get("usageMetadata") {
            self.usage = extract_gemini_usage(u);
        }

        let mut chunk = StreamDeltaChunk::default();
        if let Some(cand) = val.get("candidates").and_then(|c| c.get(0)) {
            if let Some(parts) = cand
                .get("content")
                .and_then(|c| c.get("parts"))
                .and_then(|p| p.as_array())
            {
                for p in parts {
                    let is_thought = p.get("thought").and_then(|v| v.as_bool()).unwrap_or(false);
                    if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                        if is_thought {
                            self.thinking.push_str(t);
                            chunk.thinking_delta.push_str(t);
                            chunk.has_content = true;
                        } else if !t.is_empty() {
                            self.text.push_str(t);
                            chunk.text_delta.push_str(t);
                            chunk.has_content = true;
                        }
                    } else if let Some(fc) = p.get("functionCall").or_else(|| p.get("function_call"))
                    {
                        let name = fc
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown")
                            .to_string();
                        let id = fc
                            .get("id")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| {
                                let gen = gemini_deterministic_tool_id(
                                    self.turn_index_hint,
                                    self.call_idx,
                                    &name,
                                );
                                self.call_idx += 1;
                                gen
                            });
                        let arguments = fc.get("args").cloned().unwrap_or(json!({}));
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
            }
            if cand.get("finishReason").and_then(|v| v.as_str()).is_some() {
                chunk.finished = true;
            }
        }

        if chunk.has_content || chunk.finished {
            Some(chunk)
        } else {
            None
        }
    }

    fn process_line(&mut self, line: &str) -> Option<StreamDeltaChunk> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let data = trimmed.strip_prefix("data:").map(|s| s.trim()).unwrap_or(trimmed);
        if data == "[DONE]" {
            return Some(StreamDeltaChunk {
                finished: true,
                ..Default::default()
            });
        }
        let val: Value = serde_json::from_str(data).ok()?;
        self.sse_event_count += 1;
        if self.sse_events_preview.len() < 40 {
            self.sse_events_preview
                .push(glint_protocol::truncate_utf8_preview(data, 400));
        }
        self.process_payload(&val)
    }
}

impl StreamParser for GeminiStreamParser {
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
            // Also support non-SSE JSON array responses if Gemini wasn't called with alt=sse
            if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(leftover.trim()) {
                for item in arr {
                    self.process_payload(&item);
                }
            } else {
                self.process_line(&leftover);
            }
        }

        let mut blocks = Vec::new();
        if !self.thinking.is_empty() {
            blocks.push(ContentBlock::thinking(self.thinking));
        }
        if !self.text.is_empty() {
            blocks.push(ContentBlock::text(self.text));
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

/// Parse non-streaming Gemini JSON response.
pub fn parse_non_streaming_response(
    json: &Value,
    turn_index_hint: usize,
) -> Result<StreamFinished, AdapterError> {
    let mut parser = Box::new(GeminiStreamParser::new(turn_index_hint));
    if let Value::Array(arr) = json {
        for item in arr {
            parser.process_payload(item);
        }
    } else {
        parser.process_payload(json);
    }
    Ok(parser.finish())
}

/// Serialize normalized turn into Gemini `generateContent` JSON request body for replay.
pub fn serialize_request(
    _model: &str,
    system_blocks: &[ContentBlock],
    tools: &[ToolDefinition],
    messages: &[&UnifiedMessage],
    max_tokens: Option<u32>,
    temperature: Option<f64>,
) -> Value {
    let mut contents = Vec::new();
    for msg in messages {
        let role = match msg.role {
            Role::Assistant => "model",
            Role::User | Role::Tool => "user",
        };
        let mut parts = Vec::new();
        for b in &msg.blocks {
            match b {
                ContentBlock::Text { text, .. } => {
                    parts.push(json!({ "text": text }));
                }
                ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                    ..
                } => {
                    parts.push(json!({
                        "functionCall": {
                            "id": id,
                            "name": name,
                            "args": arguments,
                        }
                    }));
                }
                ContentBlock::ToolResult {
                    tool_call_id,
                    name,
                    content,
                    ..
                } => {
                    let parsed_resp: Value = serde_json::from_str(content)
                        .unwrap_or_else(|_| json!({ "result": content }));
                    parts.push(json!({
                        "functionResponse": {
                            "id": tool_call_id,
                            "name": name.as_deref().unwrap_or("tool"),
                            "response": parsed_resp,
                        }
                    }));
                }
                ContentBlock::Thinking { .. } | ContentBlock::Image { .. } => {}
            }
        }
        if !parts.is_empty() {
            contents.push(json!({ "role": role, "parts": parts }));
        }
    }

    let mut body = json!({ "contents": contents });
    let sys_parts: Vec<Value> = system_blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text, .. } => Some(json!({ "text": text })),
            _ => None,
        })
        .collect();
    if !sys_parts.is_empty() {
        body["systemInstruction"] = json!({ "parts": sys_parts });
    }
    if !tools.is_empty() {
        let decls: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description.as_deref().unwrap_or(""),
                    "parameters": t.input_schema,
                })
            })
            .collect();
        body["tools"] = json!([{ "functionDeclarations": decls }]);
    }
    let mut gen_cfg = serde_json::Map::new();
    if let Some(mt) = max_tokens {
        gen_cfg.insert("maxOutputTokens".into(), json!(mt));
    }
    if let Some(temp) = temperature {
        gen_cfg.insert("temperature".into(), json!(temp));
    }
    if !gen_cfg.is_empty() {
        body["generationConfig"] = Value::Object(gen_cfg);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gemini_deterministic_tool_id_and_thought() {
        let mut parser = Box::new(GeminiStreamParser::new(3));
        let sse = "data: {\"modelVersion\":\"gemini-2.5-pro\",\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"thought\":true,\"text\":\"Thinking step 1\"},{\"functionCall\":{\"name\":\"search_code\",\"args\":{\"q\":\"merkle\"}}}]}}],\"usageMetadata\":{\"promptTokenCount\":3200,\"cachedContentTokenCount\":2000,\"candidatesTokenCount\":45,\"thoughtsTokenCount\":30}}\n\n";
        parser.feed(sse.as_bytes());
        let finished = parser.finish();
        assert_eq!(finished.usage.input_tokens, 3200);
        assert_eq!(finished.usage.cached_input_tokens, 2000);
        assert_eq!(finished.usage.reasoning_tokens, 30);
        assert_eq!(finished.output_message.blocks.len(), 2);
        match &finished.output_message.blocks[1] {
            ContentBlock::ToolCall { id, name, .. } => {
                assert_eq!(id, "gemini_tc_3_0_search_code");
                assert_eq!(name, "search_code");
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }
}
