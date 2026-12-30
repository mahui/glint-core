//! OpenTelemetry GenAI & MCP Semantic Conventions export + OTLP/HTTP JSON ingest
//! (covers OTel `gen_ai.*`, `mcp.*`, and merged OpenInference `llm.*` attributes).

use crate::ipc::{McpEvent, TapDirection, TapProtocol};
use crate::pricing::calculate_cost_usd;
use crate::redact::{redact_text, redact_turn};
use crate::types::{
    ContentBlock, Provider, Role, TimingMetrics, UnifiedMessage, UnifiedTurn, UnifiedUsage,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;

/// Convert a session's turns & MCP events into a standard OTLP/HTTP JSON `ExportTraceServiceRequest`.
/// Privacy default: `include_prompts` defaults to `false` (and when enabled, always runs regex redaction
/// per OTel GenAI privacy specification).
pub fn export_session_otlp_json(
    session_id: &str,
    turns: &[UnifiedTurn],
    mcp_events: &[McpEvent],
    include_redacted_prompts: bool,
) -> Value {
    let trace_id = pad_hex_id(session_id, 32);
    let mut spans = Vec::new();

    for turn in turns {
        let t = if include_redacted_prompts {
            redact_turn(turn)
        } else {
            turn.clone()
        };
        let span_id = pad_hex_id(&t.id, 16);
        let parent_span_id = t
            .parent_turn_id
            .as_deref()
            .map(|pid| pad_hex_id(pid, 16))
            .unwrap_or_default();

        let start_ns = (t.created_at_ms.max(0) as u128) * 1_000_000;
        let end_ns = start_ns + (t.timing.total_ms as u128) * 1_000_000;

        let mut attrs = vec![
            otel_attr_str("gen_ai.operation.name", if t.context_compacted { "compact" } else { "chat" }),
            otel_attr_str("gen_ai.system", t.provider.as_str()),
            otel_attr_str("gen_ai.request.model", &t.model),
            otel_attr_str("gen_ai.conversation.id", &t.session_id),
            otel_attr_int("gen_ai.usage.input_tokens", t.usage.input_tokens as i64),
            otel_attr_int("gen_ai.usage.output_tokens", t.usage.output_tokens as i64),
            otel_attr_int(
                "gen_ai.usage.cache_read.input_tokens",
                t.usage.cached_input_tokens as i64,
            ),
            otel_attr_int(
                "gen_ai.usage.cache_creation.input_tokens",
                t.usage.cache_write_tokens as i64,
            ),
            otel_attr_int("gen_ai.usage.reasoning_tokens", t.usage.reasoning_tokens as i64),
            otel_attr_double("gen_ai.client.operation.duration", t.timing.total_ms as f64 / 1000.0),
            otel_attr_double(
                "gen_ai.server.time_to_first_token",
                t.timing.ttft_ms as f64 / 1000.0,
            ),
            otel_attr_double("glint.cost_usd", t.cost_usd),
            otel_attr_int("glint.tools_schema_tokens", t.tools_schema_tokens as i64),
            otel_attr_str("glint.client_name", &t.client_name),
        ];

        if include_redacted_prompts {
            let prompt_preview = t
                .input_messages
                .last()
                .map(|m| redact_text(&m.combined_text()))
                .unwrap_or_default();
            let output_preview = redact_text(&t.output_message.combined_text());
            attrs.push(otel_attr_str("gen_ai.input.messages.redacted", &prompt_preview));
            attrs.push(otel_attr_str("gen_ai.output.messages.redacted", &output_preview));
        }

        let mut span = json!({
            "traceId": trace_id,
            "spanId": span_id,
            "name": format!("chat {}", t.model),
            "kind": 3, // SPAN_KIND_CLIENT
            "startTimeUnixNano": start_ns.to_string(),
            "endTimeUnixNano": end_ns.to_string(),
            "attributes": attrs,
            "status": {
                "code": if t.has_error { 2 } else { 1 },
                "message": t.error_message.unwrap_or_default(),
            }
        });
        if !parent_span_id.is_empty() {
            span["parentSpanId"] = json!(parent_span_id);
        }
        spans.push(span);
    }

    for ev in mcp_events {
        let span_id = pad_hex_id(&ev.id, 16);
        let parent_span_id = ev
            .linked_turn_id
            .as_deref()
            .map(|pid| pad_hex_id(pid, 16))
            .unwrap_or_default();
        let dur_ms = ev.duration_ms.unwrap_or(1);
        let end_ns = (ev.timestamp_ms.max(0) as u128) * 1_000_000;
        let start_ns = end_ns.saturating_sub((dur_ms as u128) * 1_000_000);

        let mut attrs = vec![
            otel_attr_str("gen_ai.operation.name", "execute_tool"),
            otel_attr_str("mcp.method.name", &ev.method),
            otel_attr_str("mcp.server.name", &ev.server_name),
            otel_attr_str("glint.protocol", ev.protocol.as_str()),
            otel_attr_double("mcp.server.operation.duration", dur_ms as f64 / 1000.0),
            otel_attr_int("mcp.payload.bytes", ev.payload_bytes as i64),
        ];
        if let Some(tool) = &ev.tool_name {
            attrs.push(otel_attr_str("gen_ai.tool.name", tool));
        }
        if let Some(rt) = &ev.result_type {
            attrs.push(otel_attr_str("mcp.mrtr.result_type", rt));
        }

        let mut span = json!({
            "traceId": trace_id,
            "spanId": span_id,
            "name": format!("{} {}", ev.protocol.as_str(), ev.tool_name.as_deref().unwrap_or(&ev.method)),
            "kind": 3,
            "startTimeUnixNano": start_ns.to_string(),
            "endTimeUnixNano": end_ns.to_string(),
            "attributes": attrs,
            "status": {
                "code": if ev.is_error { 2 } else { 1 }
            }
        });
        if !parent_span_id.is_empty() {
            span["parentSpanId"] = json!(parent_span_id);
        }
        spans.push(span);
    }

    json!({
        "resourceSpans": [{
            "resource": {
                "attributes": [
                    otel_attr_str("service.name", "glint-local-debugger"),
                    otel_attr_str("telemetry.sdk.name", "glint"),
                    otel_attr_str("gen_ai.conversation.id", session_id)
                ]
            },
            "scopeSpans": [{
                "scope": {
                    "name": "dev.glint.otel",
                    "version": "0.2.0"
                },
                "spans": spans
            }]
        }]
    })
}

/// Result of parsing an incoming OTLP/HTTP JSON (`POST /v1/traces`) batch.
#[derive(Debug, Default)]
pub struct ParsedOtlpBatch {
    pub turns: Vec<UnifiedTurn>,
    pub mcp_events: Vec<McpEvent>,
}

/// Ingest standard OTLP/HTTP JSON spans emitted by OpenTelemetry GenAI (`gen_ai.*`),
/// OpenInference (`llm.*` / `openinference.*`), or OpenLLMetry SDKs.
pub fn parse_otlp_traces_json(payload: &Value) -> ParsedOtlpBatch {
    let mut out = ParsedOtlpBatch::default();
    let Some(res_spans) = payload.get("resourceSpans").and_then(|v| v.as_array()) else {
        return out;
    };

    for rs in res_spans {
        let res_attrs = extract_otel_attrs(
            rs.get("resource")
                .and_then(|r| r.get("attributes"))
                .and_then(|a| a.as_array()),
        );
        let service_name = res_attrs
            .get("service.name")
            .cloned()
            .unwrap_or_else(|| "otel-agent".to_string());

        let Some(scope_spans) = rs.get("scopeSpans").and_then(|v| v.as_array()) else {
            continue;
        };
        for ss in scope_spans {
            let Some(spans) = ss.get("spans").and_then(|v| v.as_array()) else {
                continue;
            };
            for span in spans {
                let attrs = extract_otel_attrs(span.get("attributes").and_then(|a| a.as_array()));
                let op_name = attrs
                    .get("gen_ai.operation.name")
                    .or_else(|| attrs.get("openinference.span.kind"))
                    .map(|s| s.to_ascii_lowercase())
                    .unwrap_or_default();

                let trace_id = span
                    .get("traceId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let span_id = span
                    .get("spanId")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                let parent_span_id = span
                    .get("parentSpanId")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string());

                let start_ms = parse_unix_nano_to_ms(span.get("startTimeUnixNano"));
                let end_ms = parse_unix_nano_to_ms(span.get("endTimeUnixNano"));
                let duration_ms = end_ms.saturating_sub(start_ms) as u64;

                let session_id = attrs
                    .get("gen_ai.conversation.id")
                    .or_else(|| attrs.get("session.id"))
                    .cloned()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        if !trace_id.is_empty() {
                            format!("otel-{}", &trace_id[..trace_id.len().min(16)])
                        } else {
                            format!("otel-{service_name}")
                        }
                    });

                let is_error = span
                    .get("status")
                    .and_then(|s| s.get("code"))
                    .and_then(|c| c.as_u64())
                    == Some(2);

                // Tool / MCP Span
                if op_name == "execute_tool"
                    || op_name == "tool"
                    || attrs.contains_key("mcp.method.name")
                    || attrs.contains_key("gen_ai.tool.name")
                {
                    let method = attrs
                        .get("mcp.method.name")
                        .cloned()
                        .unwrap_or_else(|| "tools/call".to_string());
                    let tool_name = attrs
                        .get("gen_ai.tool.name")
                        .or_else(|| attrs.get("tool.name"))
                        .cloned();
                    let server_name = attrs
                        .get("mcp.server.name")
                        .cloned()
                        .unwrap_or_else(|| service_name.clone());
                    let preview = attrs
                        .get("output.value")
                        .or_else(|| attrs.get("input.value"))
                        .cloned();
                    let payload_bytes = preview.as_ref().map(|s| s.len()).unwrap_or(0);

                    out.mcp_events.push(McpEvent {
                        id: format!("otel-{span_id}"),
                        session_id,
                        linked_turn_id: parent_span_id.map(|p| format!("otel-{p}")),
                        client_name: service_name.clone(),
                        server_name,
                        direction: TapDirection::ServerToClient,
                        method,
                        tool_name,
                        rpc_id: Some(span_id),
                        duration_ms: Some(duration_ms),
                        payload_bytes,
                        is_error,
                        timestamp_ms: if end_ms > 0 {
                            end_ms
                        } else {
                            chrono::Utc::now().timestamp_millis()
                        },
                        raw_blob_hash: None,
                        preview,
                        truncated: None,
                        protocol: TapProtocol::Mcp,
                        traceparent: if !trace_id.is_empty() {
                            Some(format!("00-{trace_id}-0000000000000001-01"))
                        } else {
                            None
                        },
                        mcp_protocol_version: None,
                        result_type: None,
                        task_id: None,
                        ui_resource_uri: None,
                    });
                    continue;
                }

                // LLM Inference Span (`gen_ai.operation.name == chat|generate_content|text_completion` or `llm.model_name`)
                let model = attrs
                    .get("gen_ai.request.model")
                    .or_else(|| attrs.get("gen_ai.response.model"))
                    .or_else(|| attrs.get("llm.model_name"))
                    .cloned();
                if let Some(model_name) = model {
                    let provider_str = attrs
                        .get("gen_ai.system")
                        .or_else(|| attrs.get("gen_ai.provider.name"))
                        .or_else(|| attrs.get("llm.provider"))
                        .map(|s| s.as_str())
                        .unwrap_or("openai");
                    let provider = provider_str.parse::<Provider>().unwrap_or(Provider::OpenAI);

                    let in_tok = parse_attr_u32(
                        &attrs,
                        &["gen_ai.usage.input_tokens", "llm.token_count.prompt"],
                    );
                    let cached_tok = parse_attr_u32(
                        &attrs,
                        &[
                            "gen_ai.usage.cache_read.input_tokens",
                            "llm.token_count.prompt_details.cache_read",
                        ],
                    );
                    let cache_write_tok = parse_attr_u32(
                        &attrs,
                        &["gen_ai.usage.cache_creation.input_tokens"],
                    );
                    let out_tok = parse_attr_u32(
                        &attrs,
                        &["gen_ai.usage.output_tokens", "llm.token_count.completion"],
                    );
                    let reasoning_tok = parse_attr_u32(
                        &attrs,
                        &[
                            "gen_ai.usage.reasoning_tokens",
                            "llm.token_count.completion_details.reasoning",
                        ],
                    );

                    let usage = UnifiedUsage {
                        input_tokens: in_tok,
                        cached_input_tokens: cached_tok,
                        cache_write_tokens: cache_write_tok,
                        output_tokens: out_tok,
                        reasoning_tokens: reasoning_tok,
                    };

                    let input_text = attrs
                        .get("input.value")
                        .or_else(|| attrs.get("gen_ai.prompt"))
                        .cloned()
                        .unwrap_or_else(|| {
                            span.get("name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("OTLP Span")
                                .to_string()
                        });
                    let output_text = attrs
                        .get("output.value")
                        .or_else(|| attrs.get("gen_ai.completion"))
                        .cloned()
                        .unwrap_or_default();

                    let mut turn = UnifiedTurn::new(provider, model_name);
                    turn.id = format!("otel-{span_id}");
                    turn.session_id = session_id;
                    turn.parent_turn_id = parent_span_id.map(|p| format!("otel-{p}"));
                    turn.client_name = service_name.clone();
                    turn.input_messages = vec![UnifiedMessage::text(Role::User, input_text)];
                    turn.output_message = UnifiedMessage::new(
                        Role::Assistant,
                        if output_text.is_empty() {
                            vec![]
                        } else {
                            vec![ContentBlock::text(output_text)]
                        },
                    );
                    turn.usage = usage;
                    turn.timing = TimingMetrics {
                        ttft_ms: (attrs
                            .get("gen_ai.server.time_to_first_token")
                            .and_then(|s| s.parse::<f64>().ok())
                            .map(|sec| (sec * 1000.0) as u64))
                            .unwrap_or(duration_ms / 3),
                        total_ms: duration_ms,
                        tps: TimingMetrics::compute_tps(out_tok, duration_ms / 3, duration_ms),
                    };
                    turn.cost_usd = calculate_cost_usd(turn.provider, &turn.model, &turn.usage);
                    turn.has_error = is_error;
                    turn.created_at_ms = if start_ms > 0 {
                        start_ms
                    } else {
                        chrono::Utc::now().timestamp_millis()
                    };
                    out.turns.push(turn);
                }
            }
        }
    }

    out
}

/// Session-level runaway loop / spin telemetry aligned with OTel GenAI metrics
/// (`gen_ai.invoke_agent.inference_calls` vs `gen_ai.invoke_agent.tool_calls`) & OWASP ASI08.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoopHealthMetrics {
    pub inference_calls: u32,
    pub tool_calls: u32,
    pub inference_to_tool_ratio: f64,
    pub consecutive_errors: u32,
    pub repeated_tool_loops: u32,
    pub is_spinning: bool,
    pub warning_message: Option<String>,
}

/// Analyze a session's turns & MCP events for runaway agent spin/retry loops (OTel + OWASP ASI08).
pub fn detect_runaway_loop(
    turns: &[crate::types::TurnSummary],
    mcp_events: &[McpEvent],
) -> LoopHealthMetrics {
    let non_replay: Vec<_> = turns.iter().filter(|t| !t.is_replay).collect();
    let inference_calls = non_replay.len() as u32;
    let tool_calls = mcp_events
        .iter()
        .filter(|e| e.direction == TapDirection::ClientToServer)
        .count() as u32;

    let ratio = if tool_calls == 0 {
        inference_calls as f64
    } else {
        inference_calls as f64 / tool_calls as f64
    };

    let mut consecutive_errors = 0u32;
    for t in non_replay.iter().rev() {
        if t.has_error {
            consecutive_errors += 1;
        } else {
            break;
        }
    }

    // Check repeated identical MCP calls within the session
    let mut call_counts: HashMap<String, u32> = HashMap::new();
    for ev in mcp_events {
        if ev.direction == TapDirection::ClientToServer {
            let key = format!(
                "{}:{}:{}",
                ev.server_name,
                ev.tool_name.as_deref().unwrap_or(&ev.method),
                ev.preview.as_deref().unwrap_or("")
            );
            *call_counts.entry(key).or_insert(0) += 1;
        }
    }
    let repeated_tool_loops = call_counts.values().filter(|&&c| c >= 3).count() as u32;

    // Spin signal per OTel GenAI guidance: high inference calls with stalled/zero tool progress,
    // repeated identical tool calls (>=3), or >=3 consecutive LLM errors
    let mut reasons = Vec::new();
    if inference_calls >= 5 && ratio >= 4.0 {
        reasons.push(format!(
            "High inference_calls/tool_calls ratio ({inference_calls}/{tool_calls} = {ratio:.1}x) — possible spin loop"
        ));
    }
    if consecutive_errors >= 3 {
        reasons.push(format!(
            "{consecutive_errors} consecutive LLM errors detected (ASI08 cascading retry)"
        ));
    }
    if repeated_tool_loops > 0 {
        reasons.push(format!(
            "{repeated_tool_loops} repeated identical tool call loop(s) (≥3 identical calls)"
        ));
    }

    let is_spinning = !reasons.is_empty();
    LoopHealthMetrics {
        inference_calls,
        tool_calls,
        inference_to_tool_ratio: (ratio * 100.0).round() / 100.0,
        consecutive_errors,
        repeated_tool_loops,
        is_spinning,
        warning_message: if reasons.is_empty() {
            None
        } else {
            Some(reasons.join("; "))
        },
    }
}

fn pad_hex_id(seed: &str, target_len: usize) -> String {
    let hex = crate::types::sha256_hex(seed.as_bytes());
    hex[..target_len.min(hex.len())].to_string()
}

fn otel_attr_str(key: &str, val: &str) -> Value {
    json!({ "key": key, "value": { "stringValue": val } })
}

fn otel_attr_int(key: &str, val: i64) -> Value {
    json!({ "key": key, "value": { "intValue": val.to_string() } })
}

fn otel_attr_double(key: &str, val: f64) -> Value {
    json!({ "key": key, "value": { "doubleValue": val } })
}

fn extract_otel_attrs(attrs: Option<&Vec<Value>>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Some(arr) = attrs else {
        return map;
    };
    for item in arr {
        let Some(k) = item.get("key").and_then(|v| v.as_str()) else {
            continue;
        };
        if let Some(val_obj) = item.get("value") {
            let extracted = val_obj
                .get("stringValue")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| {
                    val_obj
                        .get("intValue")
                        .map(|v| v.as_str().map(|s| s.to_string()).unwrap_or_else(|| v.to_string()))
                })
                .or_else(|| val_obj.get("doubleValue").map(|v| v.to_string()))
                .or_else(|| val_obj.get("boolValue").map(|v| v.to_string()));
            if let Some(s) = extracted {
                map.insert(k.to_string(), s);
            }
        }
    }
    map
}

fn parse_attr_u32(map: &HashMap<String, String>, keys: &[&str]) -> u32 {
    for k in keys {
        if let Some(v) = map.get(*k) {
            if let Ok(n) = v.parse::<u32>() {
                return n;
            }
        }
    }
    0
}

fn parse_unix_nano_to_ms(v: Option<&Value>) -> i64 {
    let raw = match v {
        Some(Value::String(s)) => s.parse::<u128>().ok(),
        Some(Value::Number(n)) => n.as_u64().map(|x| x as u128),
        _ => None,
    };
    raw.map(|ns| (ns / 1_000_000) as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_otlp_roundtrip_export_redacts_by_default_and_ingests_gen_ai_spans() {
        let mut t = UnifiedTurn::new(Provider::Anthropic, "claude-3-7-sonnet-20250219");
        t.session_id = "sess-otel-1".into();
        t.input_messages = vec![UnifiedMessage::text(
            Role::User,
            "My key is sk-ant-api03-secret1234567890abcdef",
        )];
        t.usage = UnifiedUsage {
            input_tokens: 1500,
            cached_input_tokens: 1000,
            cache_write_tokens: 0,
            output_tokens: 200,
            reasoning_tokens: 0,
        };

        // Default export omits raw prompts
        let exported_min = export_session_otlp_json("sess-otel-1", &[t.clone()], &[], false);
        assert!(!exported_min.to_string().contains("sk-ant-api03"));

        // Export with redacted prompts enabled still strips secrets
        let exported_redacted = export_session_otlp_json("sess-otel-1", &[t], &[], true);
        let text = exported_redacted.to_string();
        assert!(!text.contains("sk-ant-api03"));
        assert!(text.contains("[REDACTED_ANTHROPIC_KEY]"));

        // Ingest OTLP JSON back into Glint UnifiedTurn
        let parsed = parse_otlp_traces_json(&exported_min);
        assert_eq!(parsed.turns.len(), 1);
        assert_eq!(parsed.turns[0].model, "claude-3-7-sonnet-20250219");
        assert_eq!(parsed.turns[0].usage.input_tokens, 1500);
        assert_eq!(parsed.turns[0].usage.cached_input_tokens, 1000);
    }
}
