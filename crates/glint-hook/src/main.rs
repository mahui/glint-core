use clap::Parser;
use glint_protocol::{HookEvent, HookEventType, IpcEnvelope};
use serde_json::Value;
use std::io::{IsTerminal, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(
    name = "glint-hook",
    about = "Fail-open lifecycle hook reporter for Claude Code & Google Antigravity"
)]
struct Args {
    /// Client name (claude-code | antigravity)
    #[arg(long, default_value = "claude-code")]
    client: String,

    /// Hook event type (SessionStart, PreInvocation, PostInvocation, PreToolUse, PostToolUse, Stop)
    #[arg(long, default_value = "PreToolUse")]
    event: String,

    /// Glint local IPC port
    #[arg(long, default_value_t = 9091, env = "GLINT_IPC_PORT")]
    port: u16,
}

fn main() {
    let args = Args::parse();

    // Read JSON payload from stdin if piped (fail-open if empty or invalid)
    let mut stdin_text = String::new();
    if !std::io::stdin().is_terminal() {
        let _ = std::io::stdin()
            .take(512 * 1024)
            .read_to_string(&mut stdin_text);
    }

    let payload: Value = serde_json::from_str(stdin_text.trim()).unwrap_or_else(|_| {
        if stdin_text.trim().is_empty() {
            Value::Object(serde_json::Map::new())
        } else {
            serde_json::json!({ "raw": stdin_text.trim() })
        }
    });

    let event_type = args
        .event
        .parse::<HookEventType>()
        .or_else(|_| {
            payload
                .get("hook_event_name")
                .or_else(|| payload.get("event"))
                .and_then(|v| v.as_str())
                .unwrap_or("PreToolUse")
                .parse::<HookEventType>()
        })
        .unwrap_or(HookEventType::PreToolUse);

    let session_id = payload
        .get("session_id")
        .or_else(|| payload.get("sessionId"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let workspace_path = payload
        .get("cwd")
        .or_else(|| payload.get("workspace_path"))
        .or_else(|| payload.get("workspacePath"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        });

    let tool_name = payload
        .get("tool_name")
        .or_else(|| payload.get("toolName"))
        .or_else(|| payload.get("tool").and_then(|t| t.get("name")))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let tool_call_id = payload
        .get("tool_use_id")
        .or_else(|| payload.get("tool_call_id"))
        .or_else(|| payload.get("toolCallId"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let event = HookEvent {
        id: uuid::Uuid::new_v4().to_string(),
        ts_ms: chrono::Utc::now().timestamp_millis(),
        client: args.client,
        event_type,
        session_id,
        workspace_path,
        tool_name,
        tool_call_id,
        payload,
    };

    // Fail-open synchronous connect (20ms) + write (50ms): NEVER fail or block host agent!
    if let Ok(line) = IpcEnvelope::Hook(event).to_ndjson_line() {
        let addr = SocketAddr::from(([127, 0, 0, 1], args.port));
        if let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(20)) {
            let _ = stream.set_nodelay(true);
            let _ = stream.set_write_timeout(Some(Duration::from_millis(50)));
            let _ = stream.write_all(line.as_bytes());
            let _ = stream.flush();
        }
    }
}
