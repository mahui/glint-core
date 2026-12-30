use serde::{Deserialize, Serialize};
use serde_json::Value;

/// All 8 canonical task lifecycle states defined by A2A v1.0 (AAIF).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum A2aTaskState {
    Submitted,
    Working,
    InputRequired,
    Completed,
    Failed,
    Canceled,
    Rejected,
    AuthRequired,
    Unknown,
}

impl A2aTaskState {
    pub fn parse_loose(s: &str) -> Self {
        match s.to_ascii_lowercase().replace('_', "-").as_str() {
            "submitted" => Self::Submitted,
            "working" | "running" | "in-progress" => Self::Working,
            "input-required" => Self::InputRequired,
            "completed" | "done" => Self::Completed,
            "failed" | "error" => Self::Failed,
            "canceled" | "cancelled" => Self::Canceled,
            "rejected" => Self::Rejected,
            "auth-required" => Self::AuthRequired,
            _ => Self::Unknown,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Submitted => "submitted",
            Self::Working => "working",
            Self::InputRequired => "input-required",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Canceled => "canceled",
            Self::Rejected => "rejected",
            Self::AuthRequired => "auth-required",
            Self::Unknown => "unknown",
        }
    }
}

/// Captured horizontal Agent2Agent (A2A v1.0) task delegation or AgentCard event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct A2aEvent {
    pub id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_turn_id: Option<String>,
    pub remote_agent_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub a2a_version: Option<String>,
    pub operation: String, // e.g. agent_card | message/send | message/stream | tasks/get | tasks/cancel
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub task_state: A2aTaskState,
    /// True if `/.well-known/agent-card.json` contained JWS signature metadata (Signed Agent Card).
    #[serde(default)]
    pub has_signed_card: bool,
    #[serde(default)]
    pub artifact_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub payload_bytes: usize,
    #[serde(default)]
    pub is_error: bool,
    pub timestamp_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_blob_hash: Option<String>,
}

/// Captured AG-UI v1.0 (Agent-User Interaction) / A2UI declarative UI stream event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgUiEvent {
    pub id: String,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    /// e.g. RUN_STARTED, TEXT_MESSAGE_CONTENT, TOOL_CALL_START, STATE_SNAPSHOT, STATE_DELTA, INTERRUPT, A2UI_SURFACE_UPDATE
    pub event_type: String,
    /// True if payload carries an A2UI declarative component surface (`surfaceUpdate` / `beginRendering`).
    #[serde(default)]
    pub is_a2ui: bool,
    /// True if this event represents a Human-in-the-Loop `INTERRUPT` pause.
    #[serde(default)]
    pub is_interrupt: bool,
    /// Number of RFC 6902 JSON Patch operations when `event_type == "STATE_DELTA"`.
    #[serde(default)]
    pub patch_ops_count: u32,
    pub timestamp_ms: i64,
    #[serde(default)]
    pub payload_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_json: Option<Value>,
}

/// Apply RFC 6902 JSON Patch operations (`add`, `replace`, `remove`) to reconstruct AG-UI `STATE_DELTA`.
pub fn apply_json_patch(base: &Value, ops: &[Value]) -> Value {
    let mut doc = base.clone();
    for op in ops {
        let action = op.get("op").and_then(|v| v.as_str()).unwrap_or("");
        let path = op.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let val = op.get("value").cloned().unwrap_or(Value::Null);
        let segments: Vec<String> = path
            .trim_start_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .map(|s| s.replace("~1", "/").replace("~0", "~"))
            .collect();
        if segments.is_empty() {
            if action == "replace" || action == "add" {
                doc = val;
            }
            continue;
        }
        apply_patch_segments(&mut doc, &segments, action, val);
    }
    doc
}

fn apply_patch_segments(target: &mut Value, segments: &[String], action: &str, val: Value) {
    if segments.len() == 1 {
        let key = &segments[0];
        match target {
            Value::Object(map) => match action {
                "add" | "replace" => {
                    map.insert(key.clone(), val);
                }
                "remove" => {
                    map.remove(key);
                }
                _ => {}
            },
            Value::Array(arr) => {
                if key == "-" && action == "add" {
                    arr.push(val);
                } else if let Ok(idx) = key.parse::<usize>() {
                    match action {
                        "add" if idx <= arr.len() => arr.insert(idx, val),
                        "replace" if idx < arr.len() => arr[idx] = val,
                        "remove" if idx < arr.len() => {
                            arr.remove(idx);
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        return;
    }

    let head = &segments[0];
    let tail = &segments[1..];
    match target {
        Value::Object(map) => {
            let child = map
                .entry(head.clone())
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            apply_patch_segments(child, tail, action, val);
        }
        Value::Array(arr) => {
            if let Ok(idx) = head.parse::<usize>() {
                if let Some(child) = arr.get_mut(idx) {
                    apply_patch_segments(child, tail, action, val);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_ag_ui_state_delta_json_patch() {
        let state = json!({"step": 1, "items": ["a"], "status": "idle"});
        let patched = apply_json_patch(
            &state,
            &[
                json!({"op": "replace", "path": "/status", "value": "working"}),
                json!({"op": "add", "path": "/items/-", "value": "b"}),
                json!({"op": "remove", "path": "/step"}),
            ],
        );
        assert_eq!(patched["status"], "working");
        assert_eq!(patched["items"], json!(["a", "b"]));
        assert!(patched.get("step").is_none());
    }
}
