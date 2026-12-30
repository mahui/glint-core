use crate::types::TruncatedField;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Direction of an intercepted MCP JSON-RPC frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TapDirection {
    ClientToServer,
    ServerToClient,
}

impl TapDirection {
    pub fn as_str(&self) -> &'static str {
        match self {
            TapDirection::ClientToServer => "client_to_server",
            TapDirection::ServerToClient => "server_to_client",
        }
    }

    pub fn arrow(&self) -> &'static str {
        match self {
            TapDirection::ClientToServer => "->",
            TapDirection::ServerToClient => "<-",
        }
    }
}

/// Stdio/HTTP JSON-RPC protocol carried by `glint-tap` or reverse proxy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TapProtocol {
    #[default]
    Mcp,
    /// Zed / JetBrains Agent Client Protocol (ACP) — "LSP for AI Coding Agents"
    Acp,
}

impl TapProtocol {
    pub fn as_str(&self) -> &'static str {
        match self {
            TapProtocol::Mcp => "mcp",
            TapProtocol::Acp => "acp",
        }
    }
}

/// Packet emitted by `glint-tap` over TCP NDJSON (`127.0.0.1:9091`) (spec §3.4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TapPacket {
    pub ts_ms: i64,
    pub client: String,
    pub server: String,
    pub direction: TapDirection,
    #[serde(default)]
    pub protocol: TapProtocol,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpc_id: Option<Value>,
    pub payload_bytes: usize,
    /// Inline raw JSON when payload <= 256KB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_json: Option<String>,
    /// Local Zstd-compressed temp file path when payload > 256KB (spec §3.4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_path: Option<String>,
}

/// Stored / UI-facing MCP or ACP event correlated with sessions and turns (spec §3.5 + MCP 2026-07-28).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpEvent {
    pub id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_turn_id: Option<String>,
    pub client_name: String,
    pub server_name: String,
    pub direction: TapDirection,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpc_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    pub payload_bytes: usize,
    #[serde(default)]
    pub is_error: bool,
    pub timestamp_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_blob_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<TruncatedField>,
    /// Protocol variant: MCP (2026-07-28) or ACP (Zed/JetBrains editor protocol).
    #[serde(default)]
    pub protocol: TapProtocol,
    /// W3C `traceparent` extracted from MCP `_meta.traceparent` (OTel MCP semantic conventions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traceparent: Option<String>,
    /// Stateless MCP 2026-07-28 protocol version declared inside `_meta`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_protocol_version: Option<String>,
    /// MRTR (SEP-2322) resultType: `"complete"` or `"input_required"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_type: Option<String>,
    /// Async task ID from `io.modelcontextprotocol/tasks` extension (SEP-2663).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// MCP Apps (SEP-1865) sandboxed iframe resource URI (`ui://...`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_resource_uri: Option<String>,
}

/// Agent lifecycle hook event types supported by Claude Code & Google Antigravity (spec §4.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum HookEventType {
    SessionStart,
    PreInvocation,
    PostInvocation,
    PreToolUse,
    PostToolUse,
    Stop,
}

impl HookEventType {
    pub fn as_str(&self) -> &'static str {
        match self {
            HookEventType::SessionStart => "SessionStart",
            HookEventType::PreInvocation => "PreInvocation",
            HookEventType::PostInvocation => "PostInvocation",
            HookEventType::PreToolUse => "PreToolUse",
            HookEventType::PostToolUse => "PostToolUse",
            HookEventType::Stop => "Stop",
        }
    }
}

impl std::str::FromStr for HookEventType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().replace(['_', '-'], "").as_str() {
            "sessionstart" => Ok(HookEventType::SessionStart),
            "preinvocation" => Ok(HookEventType::PreInvocation),
            "postinvocation" => Ok(HookEventType::PostInvocation),
            "pretooluse" => Ok(HookEventType::PreToolUse),
            "posttooluse" => Ok(HookEventType::PostToolUse),
            "stop" => Ok(HookEventType::Stop),
            other => Err(format!("unknown hook event type: {other}")),
        }
    }
}

/// Lifecycle hook event sent by `glint-hook` over TCP NDJSON (`127.0.0.1:9091`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookEvent {
    #[serde(default = "default_hook_id")]
    pub id: String,
    pub ts_ms: i64,
    pub client: String,
    pub event_type: HookEventType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub payload: Value,
}

fn default_hook_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Top-level NDJSON envelope transported on `127.0.0.1:9091`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "envelope", rename_all = "snake_case")]
pub enum IpcEnvelope {
    Tap(TapPacket),
    Hook(HookEvent),
}

impl IpcEnvelope {
    pub fn to_ndjson_line(&self) -> Result<String, serde_json::Error> {
        let mut s = serde_json::to_string(self)?;
        s.push('\n');
        Ok(s)
    }

    pub fn from_ndjson_line(line: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(line.trim())
    }
}
