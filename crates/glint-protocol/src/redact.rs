use crate::types::{ContentBlock, ToolDefinition, UnifiedMessage, UnifiedTurn};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::OnceLock;

struct RedactionRule {
    regex: Regex,
    replacement: &'static str,
}

fn redaction_rules() -> &'static [RedactionRule] {
    static RULES: OnceLock<Vec<RedactionRule>> = OnceLock::new();
    RULES.get_or_init(|| {
        vec![
            // Anthropic API keys
            RedactionRule {
                regex: Regex::new(r"sk-ant-[A-Za-z0-9_\-]{16,}").unwrap(),
                replacement: "[REDACTED_ANTHROPIC_KEY]",
            },
            // OpenAI project / standard keys
            RedactionRule {
                regex: Regex::new(r"sk-(?:proj-|svcacct-)?[A-Za-z0-9_\-]{20,}").unwrap(),
                replacement: "[REDACTED_OPENAI_KEY]",
            },
            // Google API keys
            RedactionRule {
                regex: Regex::new(r"AIza[0-9A-Za-z_\-]{30,}").unwrap(),
                replacement: "[REDACTED_GOOGLE_API_KEY]",
            },
            // GitHub tokens
            RedactionRule {
                regex: Regex::new(r"(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{30,}")
                    .unwrap(),
                replacement: "[REDACTED_GITHUB_TOKEN]",
            },
            // Slack tokens
            RedactionRule {
                regex: Regex::new(r"xox[baprs]-[0-9A-Za-z\-]{10,}").unwrap(),
                replacement: "[REDACTED_SLACK_TOKEN]",
            },
            // AWS Access Key ID
            RedactionRule {
                regex: Regex::new(r"AKIA[0-9A-Z]{16}").unwrap(),
                replacement: "[REDACTED_AWS_KEY]",
            },
            // Bearer tokens
            RedactionRule {
                regex: Regex::new(r"(?i)(Bearer\s+)[A-Za-z0-9\-\._~\+\/]{16,}=*").unwrap(),
                replacement: "${1}[REDACTED_TOKEN]",
            },
            // JWTs
            RedactionRule {
                regex: Regex::new(r"eyJ[A-Za-z0-9_\-]{10,}\.eyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}")
                    .unwrap(),
                replacement: "[REDACTED_JWT]",
            },
            // PEM private keys
            RedactionRule {
                regex: Regex::new(r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----")
                    .unwrap(),
                replacement: "[REDACTED_PRIVATE_KEY]",
            },
            // Email addresses
            RedactionRule {
                regex: Regex::new(r"[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}").unwrap(),
                replacement: "[REDACTED_EMAIL]",
            },
            // Generic secret/password/token JSON or env assignments (ignores already redacted placeholders)
            RedactionRule {
                regex: Regex::new(r#"(?i)((?:api_?key|secret|password|passwd|access_token|refresh_token)["']?\s*[:=]\s*["']?)([^\s"',;}{\[\]]{8,})"#)
                    .unwrap(),
                replacement: "${1}[REDACTED]",
            },
        ]
    })
}

/// Apply one-click regex redaction to arbitrary text (spec §5.3).
pub fn redact_text(input: &str) -> String {
    let mut out = input.to_string();
    for rule in redaction_rules() {
        out = rule.regex.replace_all(&out, rule.replacement).into_owned();
    }
    out
}

/// Recursively redact string fields in a JSON value.
pub fn redact_json(val: &Value) -> Value {
    match val {
        Value::String(s) => Value::String(redact_text(s)),
        Value::Array(arr) => Value::Array(arr.iter().map(redact_json).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), redact_json(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn redact_block(block: &ContentBlock) -> ContentBlock {
    match block {
        ContentBlock::Text {
            text,
            cache_control,
            truncated,
        } => ContentBlock::Text {
            text: redact_text(text),
            cache_control: cache_control.clone(),
            truncated: truncated.clone(),
        },
        ContentBlock::Thinking {
            thinking,
            signature,
            truncated,
        } => ContentBlock::Thinking {
            thinking: redact_text(thinking),
            signature: signature.clone(),
            truncated: truncated.clone(),
        },
        ContentBlock::ToolCall {
            id,
            name,
            arguments,
            raw_arguments,
        } => ContentBlock::ToolCall {
            id: id.clone(),
            name: name.clone(),
            arguments: redact_json(arguments),
            raw_arguments: raw_arguments.as_ref().map(|s| redact_text(s)),
        },
        ContentBlock::ToolResult {
            tool_call_id,
            name,
            content,
            is_error,
            cache_control,
            truncated,
        } => ContentBlock::ToolResult {
            tool_call_id: tool_call_id.clone(),
            name: name.clone(),
            content: redact_text(content),
            is_error: *is_error,
            cache_control: cache_control.clone(),
            truncated: truncated.clone(),
        },
        ContentBlock::Image {
            media_type,
            byte_size,
            is_base64,
            blob_hash,
            ..
        } => ContentBlock::Image {
            media_type: media_type.clone(),
            data: "[REDACTED_IMAGE_DATA]".to_string(),
            byte_size: *byte_size,
            is_base64: *is_base64,
            blob_hash: blob_hash.clone(),
        },
    }
}

fn redact_message(msg: &UnifiedMessage) -> UnifiedMessage {
    UnifiedMessage {
        role: msg.role,
        blocks: msg.blocks.iter().map(redact_block).collect(),
        muted: msg.muted,
    }
}

/// Produce a sanitized clone of a `UnifiedTurn` safe for sharing/export.
pub fn redact_turn(turn: &UnifiedTurn) -> UnifiedTurn {
    let mut cloned = turn.clone();
    cloned.system_blocks = cloned.system_blocks.iter().map(redact_block).collect();
    cloned.input_messages = cloned.input_messages.iter().map(redact_message).collect();
    cloned.output_message = redact_message(&cloned.output_message);
    if let Some(meta) = &mut cloned.http_meta {
        meta.url = redact_text(&meta.url);
        for (k, v) in meta.request_headers.iter_mut() {
            let kl = k.to_ascii_lowercase();
            if kl.contains("authorization")
                || kl.contains("api-key")
                || kl.contains("x-api-key")
                || kl.contains("cookie")
                || kl.contains("token")
            {
                *v = "[REDACTED_HEADER]".to_string();
            } else {
                *v = redact_text(v);
            }
        }
    }
    cloned
}

/// Render a `UnifiedTurn` to clean Markdown (optionally redacted).
pub fn export_turn_markdown(turn: &UnifiedTurn, sanitize: bool) -> String {
    let t = if sanitize {
        redact_turn(turn)
    } else {
        turn.clone()
    };

    let mut md = String::new();
    md.push_str(&format!(
        "# Glint Trace — {} / `{}`\n\n",
        t.provider.display_name(),
        t.model
    ));
    md.push_str(&format!(
        "- **Turn ID**: `{}`\n- **Session ID**: `{}`\n- **Client**: `{}`\n- **Latency**: TTFT `{}ms` · Total `{}ms` · `{:.1}` tok/s\n- **Tokens**: Input `{}` (Cached `{}` · Write `{}`) · Output `{}` (Reasoning `{}`) · Tool Schema `{}`\n- **Cost**: `${:.6}`\n\n",
        t.id,
        t.session_id,
        t.client_name,
        t.timing.ttft_ms,
        t.timing.total_ms,
        t.timing.tps,
        t.usage.input_tokens,
        t.usage.cached_input_tokens,
        t.usage.cache_write_tokens,
        t.usage.output_tokens,
        t.usage.reasoning_tokens,
        t.tools_schema_tokens,
        t.cost_usd
    ));

    if !t.system_blocks.is_empty() {
        md.push_str("## System Prompt\n\n");
        for block in &t.system_blocks {
            render_block_md(&mut md, block);
        }
    }

    if !t.tools.is_empty() {
        md.push_str(&format!(
            "## Tools ({} definitions, ~{} tokens)\n\n",
            t.tools.len(),
            t.tools_schema_tokens
        ));
        for tool in &t.tools {
            md.push_str(&format!(
                "- `{}` (~{} tok): {}\n",
                tool.name,
                tool.estimated_tokens,
                tool.description.as_deref().unwrap_or("")
            ));
        }
        md.push('\n');
    }

    md.push_str("## Conversation\n\n");
    for (idx, msg) in t.input_messages.iter().enumerate() {
        md.push_str(&format!("### #{idx} {}\n\n", msg.role.as_str().to_uppercase()));
        for block in &msg.blocks {
            render_block_md(&mut md, block);
        }
    }

    md.push_str("## Assistant Output\n\n");
    for block in &t.output_message.blocks {
        render_block_md(&mut md, block);
    }

    md
}

fn render_block_md(md: &mut String, block: &ContentBlock) {
    match block {
        ContentBlock::Text { text, .. } => {
            md.push_str(text);
            md.push_str("\n\n");
        }
        ContentBlock::Thinking { thinking, .. } => {
            md.push_str("<details>\n<summary>Thinking</summary>\n\n");
            md.push_str(thinking);
            md.push_str("\n\n</details>\n\n");
        }
        ContentBlock::ToolCall {
            id,
            name,
            arguments,
            ..
        } => {
            md.push_str(&format!("**Tool Call** `{name}` (`{id}`):\n```json\n"));
            md.push_str(&serde_json::to_string_pretty(arguments).unwrap_or_default());
            md.push_str("\n```\n\n");
        }
        ContentBlock::ToolResult {
            tool_call_id,
            name,
            content,
            is_error,
            ..
        } => {
            let err_tag = if *is_error { " [ERROR]" } else { "" };
            md.push_str(&format!(
                "**Tool Result** `{}` (`{tool_call_id}`){err_tag}:\n```\n{content}\n```\n\n",
                name.as_deref().unwrap_or("tool")
            ));
        }
        ContentBlock::Image {
            media_type,
            byte_size,
            ..
        } => {
            md.push_str(&format!("_[Image: {media_type}, {byte_size} bytes]_\n\n"));
        }
    }
}

/// Local Eval Snapshot exported from a captured turn (spec §5.3 & §6.1).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalSnapshot {
    pub schema_version: String,
    pub snapshot_id: String,
    pub created_at: String,
    pub source_turn_id: String,
    pub source_session_id: String,
    pub provider: String,
    pub model: String,
    pub system_blocks: Vec<ContentBlock>,
    pub tools: Vec<ToolDefinition>,
    pub input_messages: Vec<UnifiedMessage>,
    pub expected_output: UnifiedMessage,
    pub baseline_metrics: EvalBaselineMetrics,
    pub assertions: Vec<EvalAssertion>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalBaselineMetrics {
    pub input_tokens: u32,
    pub cached_input_tokens: u32,
    pub output_tokens: u32,
    pub cost_usd: f64,
    pub ttft_ms: u64,
    pub total_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EvalAssertion {
    ExpectedToolCall { name: String },
    MaxInputTokens { limit: u32 },
    MaxCostUsd { limit: f64 },
    ContainsText { substring: String },
}

/// Convert a captured turn into a reproducible Local Eval Snapshot (optionally redacted).
pub fn build_eval_snapshot(turn: &UnifiedTurn, sanitize: bool) -> EvalSnapshot {
    let t = if sanitize {
        redact_turn(turn)
    } else {
        turn.clone()
    };

    let mut assertions = Vec::new();
    for block in &t.output_message.blocks {
        if let ContentBlock::ToolCall { name, .. } = block {
            assertions.push(EvalAssertion::ExpectedToolCall { name: name.clone() });
        }
    }
    if t.usage.input_tokens > 0 {
        assertions.push(EvalAssertion::MaxInputTokens {
            limit: (t.usage.input_tokens as f64 * 1.15).ceil() as u32,
        });
    }
    if t.cost_usd > 0.0 {
        assertions.push(EvalAssertion::MaxCostUsd {
            limit: (t.cost_usd * 1.2 * 1_000_000.0).round() / 1_000_000.0,
        });
    }

    EvalSnapshot {
        schema_version: "glint.eval.v1".to_string(),
        snapshot_id: uuid::Uuid::new_v4().to_string(),
        created_at: chrono::Utc::now().to_rfc3339(),
        source_turn_id: t.id,
        source_session_id: t.session_id,
        provider: t.provider.as_str().to_string(),
        model: t.model,
        system_blocks: t.system_blocks,
        tools: t.tools,
        input_messages: t.input_messages,
        expected_output: t.output_message,
        baseline_metrics: EvalBaselineMetrics {
            input_tokens: t.usage.input_tokens,
            cached_input_tokens: t.usage.cached_input_tokens,
            output_tokens: t.usage.output_tokens,
            cost_usd: t.cost_usd,
            ttft_ms: t.timing.ttft_ms,
            total_ms: t.timing.total_ms,
        },
        assertions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_redacts_secrets() {
        let raw = "Authorization: Bearer supersecret_token_1234567890\n\
                   ANTHROPIC_API_KEY=sk-ant-api03-abcdef1234567890abcdef\n\
                   OPENAI_API_KEY=sk-proj-1234567890abcdefghijklmnop\n\
                   contact dev@example.com";
        let clean = redact_text(raw);
        assert!(!clean.contains("sk-ant-api03"));
        assert!(!clean.contains("sk-proj-12345"));
        assert!(!clean.contains("supersecret_token"));
        assert!(!clean.contains("dev@example.com"));
        assert!(clean.contains("[REDACTED_ANTHROPIC_KEY]"));
        assert!(clean.contains("[REDACTED_OPENAI_KEY]"));
        assert!(clean.contains("[REDACTED_EMAIL]"));
    }
}
