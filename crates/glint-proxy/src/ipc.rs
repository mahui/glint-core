use dashmap::DashMap;
use glint_protocol::{
    lint_mcp_payload_security, HookEvent, IpcEnvelope, McpEvent, StreamPatch, TapDirection,
    TapPacket, TapProtocol, UI_TRUNCATE_THRESHOLD_BYTES,
};
use glint_storage::GlintStorage;
use serde_json::Value;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// Extracted MCP 2026-07-28 / ACP JSON-RPC metadata fields.
#[derive(Debug, Default, Clone)]
pub struct McpMetaExtracted {
    pub method: Option<String>,
    pub tool_name: Option<String>,
    pub rpc_id: Option<String>,
    pub is_error: bool,
    pub traceparent: Option<String>,
    pub mcp_protocol_version: Option<String>,
    pub result_type: Option<String>,
    pub task_id: Option<String>,
    pub ui_resource_uri: Option<String>,
}

/// Extract MCP 2026-07-28 (`_meta`, `traceparent`, MRTR `resultType`, `tasks`, MCP Apps `ui://`)
/// and ACP (`path`, `command`, `sessionUpdate`) metadata from a JSON-RPC frame.
pub fn extract_mcp_metadata(parsed: Option<&Value>, protocol: TapProtocol) -> McpMetaExtracted {
    let Some(v) = parsed else {
        return McpMetaExtracted::default();
    };

    let method = v
        .get("method")
        .and_then(|m| m.as_str())
        .map(|s| s.to_string());

    let rpc_id = v.get("id").map(|id| match id {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    });

    let is_error = v.get("error").is_some()
        || v.pointer("/result/isError")
            .and_then(|b| b.as_bool())
            .unwrap_or(false);

    let tool_name = match protocol {
        TapProtocol::Acp => v
            .pointer("/params/path")
            .or_else(|| v.pointer("/params/command"))
            .or_else(|| v.pointer("/params/toolCall/title"))
            .or_else(|| v.pointer("/params/update/sessionUpdate"))
            .and_then(|x| x.as_str())
            .map(|s| s.to_string()),
        TapProtocol::Mcp => v
            .pointer("/params/name")
            .and_then(|n| n.as_str())
            .map(|s| s.to_string()),
    };

    let traceparent = v
        .pointer("/params/_meta/traceparent")
        .or_else(|| v.pointer("/result/_meta/traceparent"))
        .or_else(|| v.pointer("/_meta/traceparent"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());

    let mcp_protocol_version = v
        .pointer("/params/_meta/protocolVersion")
        .or_else(|| v.pointer("/result/_meta/protocolVersion"))
        .or_else(|| v.pointer("/_meta/protocolVersion"))
        .or_else(|| v.pointer("/params/protocolVersion"))
        .or_else(|| v.pointer("/result/protocolVersion"))
        .and_then(|x| match x {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        });

    let result_type = v
        .pointer("/result/resultType")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .or_else(|| {
            if v.pointer("/params/inputResponses").is_some() {
                Some("input_responses".to_string())
            } else {
                None
            }
        });

    let task_id = v
        .pointer("/result/task/taskId")
        .or_else(|| v.pointer("/result/taskId"))
        .or_else(|| v.pointer("/params/taskId"))
        .or_else(|| v.pointer("/params/_meta/io.modelcontextprotocol~1related-task/taskId"))
        .or_else(|| v.pointer("/result/_meta/io.modelcontextprotocol~1related-task/taskId"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());

    let ui_resource_uri = v
        .pointer("/result/_meta/ui/resourceUri")
        .or_else(|| v.pointer("/params/_meta/ui/resourceUri"))
        .or_else(|| v.pointer("/_meta/ui/resourceUri"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .or_else(|| find_ui_resource_uri_in_value(v));

    McpMetaExtracted {
        method,
        tool_name,
        rpc_id,
        is_error,
        traceparent,
        mcp_protocol_version,
        result_type,
        task_id,
        ui_resource_uri,
    }
}

fn find_ui_resource_uri_in_value(v: &Value) -> Option<String> {
    if let Some(tools) = v.pointer("/result/tools").and_then(|t| t.as_array()) {
        for tool in tools {
            if let Some(uri) = tool
                .pointer("/_meta/ui/resourceUri")
                .and_then(|u| u.as_str())
            {
                return Some(uri.to_string());
            }
        }
    }
    if let Some(contents) = v.pointer("/result/contents").and_then(|c| c.as_array()) {
        for item in contents {
            if let Some(uri) = item.get("uri").and_then(|u| u.as_str()) {
                if uri.starts_with("ui://") {
                    return Some(uri.to_string());
                }
            }
        }
    }
    if let Some(uri) = v.pointer("/params/uri").and_then(|u| u.as_str()) {
        if uri.starts_with("ui://") {
            return Some(uri.to_string());
        }
    }
    None
}

/// Tracks pending JSON-RPC requests to pair duration (`duration_ms`) and method/tool names on responses.
#[derive(Debug, Clone)]
struct PendingRpc {
    ts_ms: i64,
    method: String,
    tool_name: Option<String>,
    session_id: String,
    linked_turn_id: Option<String>,
    traceparent: Option<String>,
    mcp_protocol_version: Option<String>,
}

/// Cross-platform loopback IPC server (`127.0.0.1:9091`) ingesting NDJSON frames from `glint-tap` & `glint-hook` (spec §4.1).
pub struct IpcServer {
    storage: Arc<GlintStorage>,
    patch_tx: broadcast::Sender<StreamPatch>,
    pending_rpcs: Arc<DashMap<String, PendingRpc>>,
}

impl IpcServer {
    pub fn new(storage: Arc<GlintStorage>, patch_tx: broadcast::Sender<StreamPatch>) -> Self {
        Self {
            storage,
            patch_tx,
            pending_rpcs: Arc::new(DashMap::new()),
        }
    }

    pub async fn bind_and_serve(
        self: Arc<Self>,
        addr: SocketAddr,
        cancel: CancellationToken,
    ) -> std::io::Result<SocketAddr> {
        let listener = TcpListener::bind(addr).await?;
        let bound = listener.local_addr()?;
        tracing::info!("Glint IPC receiver listening on {}", bound);

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    accept_res = listener.accept() => {
                        match accept_res {
                            Ok((stream, _peer)) => {
                                let _ = stream.set_nodelay(true);
                                let srv = Arc::clone(&self);
                                tokio::spawn(async move {
                                    srv.handle_connection(stream).await;
                                });
                            }
                            Err(e) => {
                                tracing::warn!("IPC accept error: {}", e);
                            }
                        }
                    }
                }
            }
        });

        Ok(bound)
    }

    async fn handle_connection(&self, stream: TcpStream) {
        let reader = BufReader::new(stream);
        let mut lines = reader.lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }
            match IpcEnvelope::from_ndjson_line(&line) {
                Ok(IpcEnvelope::Tap(pkt)) => self.ingest_tap_packet(pkt),
                Ok(IpcEnvelope::Hook(hook)) => self.ingest_hook_event(hook),
                Err(e) => {
                    tracing::debug!("Ignoring malformed IPC NDJSON frame: {}", e);
                }
            }
        }
    }

    pub fn ingest_tap_packet(&self, pkt: TapPacket) {
        // Resolve payload: inline JSON OR >256KB Zstd offloaded temp file (spec §3.4)
        let mut raw_text = pkt.raw_json.clone();
        let mut pre_stored_blob: Option<(String, usize)> = None;

        if raw_text.is_none() {
            if let Some(blob_path) = &pkt.blob_path {
                let p = Path::new(blob_path);
                if let Ok((hash, raw_len)) = self.storage.put_precompressed_zst_file(p) {
                    pre_stored_blob = Some((hash.clone(), raw_len));
                    if let Ok(full) = self.storage.get_blob_string(&hash) {
                        raw_text = Some(full);
                    }
                    let _ = std::fs::remove_file(p);
                }
            }
        }

        let parsed: Option<Value> = raw_text
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok());
        let meta = extract_mcp_metadata(parsed.as_ref(), pkt.protocol);

        let rpc_id_str = pkt
            .rpc_id
            .as_ref()
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .or(meta.rpc_id.clone());
        let rpc_key = rpc_id_str
            .as_ref()
            .map(|id| format!("{}:{}:{}", pkt.client, pkt.server, id));

        // 1. Prefer deterministic W3C traceparent stitching (OTel / MCP 2026-07-28)
        // 2. Fallback to 30-second client correlation window
        let trace_link = meta
            .traceparent
            .as_deref()
            .and_then(|tp| self.storage.find_turn_by_traceparent(tp).ok().flatten());
        let recent_link = trace_link.or_else(|| {
            self.storage
                .find_recent_turn_for_client(&pkt.client, 30_000, pkt.ts_ms)
                .ok()
                .flatten()
                .map(|(s, t)| (s, Some(t)))
        });

        let default_prefix = match pkt.protocol {
            TapProtocol::Acp => "acp",
            TapProtocol::Mcp => "mcp",
        };

        let (session_id, linked_turn_id, method, tool_name, duration_ms, traceparent, proto_ver) =
            match pkt.direction {
                TapDirection::ClientToServer => {
                    let (sid, tid) = recent_link.unwrap_or_else(|| {
                        (format!("{default_prefix}-{}-{}", pkt.client, pkt.server), None)
                    });
                    let method = pkt
                        .method
                        .clone()
                        .or(meta.method.clone())
                        .unwrap_or_else(|| "jsonrpc.request".to_string());
                    if let Some(k) = rpc_key {
                        self.pending_rpcs.insert(
                            k,
                            PendingRpc {
                                ts_ms: pkt.ts_ms,
                                method: method.clone(),
                                tool_name: meta.tool_name.clone(),
                                session_id: sid.clone(),
                                linked_turn_id: tid.clone(),
                                traceparent: meta.traceparent.clone(),
                                mcp_protocol_version: meta.mcp_protocol_version.clone(),
                            },
                        );
                    }
                    (
                        sid,
                        tid,
                        method,
                        meta.tool_name,
                        None,
                        meta.traceparent,
                        meta.mcp_protocol_version,
                    )
                }
                TapDirection::ServerToClient => {
                    let paired = rpc_key.as_ref().and_then(|k| self.pending_rpcs.remove(k));
                    if let Some((_, req)) = paired {
                        let dur = pkt.ts_ms.saturating_sub(req.ts_ms).max(0) as u64;
                        (
                            req.session_id,
                            req.linked_turn_id,
                            format!("{} (response)", req.method),
                            req.tool_name.or(meta.tool_name),
                            Some(dur),
                            meta.traceparent.or(req.traceparent),
                            meta.mcp_protocol_version.or(req.mcp_protocol_version),
                        )
                    } else {
                        let (sid, tid) = recent_link.unwrap_or_else(|| {
                            (format!("{default_prefix}-{}-{}", pkt.client, pkt.server), None)
                        });
                        let method = pkt
                            .method
                            .clone()
                            .or(meta.method.clone())
                            .unwrap_or_else(|| "jsonrpc.response".to_string());
                        (
                            sid,
                            tid,
                            method,
                            meta.tool_name,
                            None,
                            meta.traceparent,
                            meta.mcp_protocol_version,
                        )
                    }
                }
            };

        let payload_bytes = pre_stored_blob
            .as_ref()
            .map(|(_, len)| *len)
            .unwrap_or(pkt.payload_bytes);

        let mut event = McpEvent {
            id: uuid::Uuid::new_v4().to_string(),
            session_id,
            linked_turn_id,
            client_name: pkt.client,
            server_name: pkt.server,
            direction: pkt.direction,
            method,
            tool_name,
            rpc_id: rpc_id_str,
            duration_ms,
            payload_bytes,
            is_error: meta.is_error,
            timestamp_ms: pkt.ts_ms,
            raw_blob_hash: pre_stored_blob.as_ref().map(|(h, _)| h.clone()),
            preview: raw_text
                .as_deref()
                .map(|s| glint_protocol::truncate_utf8_preview(s, 240)),
            truncated: None,
            protocol: pkt.protocol,
            traceparent,
            mcp_protocol_version: proto_ver,
            result_type: meta.result_type,
            task_id: meta.task_id,
            ui_resource_uri: meta.ui_resource_uri,
        };

        if let Some(raw) = raw_text.as_deref() {
            for f in lint_mcp_payload_security(&event, raw) {
                tracing::warn!(
                    "[OWASP {}] {} on {}/{}: {}",
                    f.owasp_code,
                    f.title,
                    event.server_name,
                    event.method,
                    f.detail
                );
            }
        }

        let save_res = if pre_stored_blob.is_some() {
            if let Some((h, len)) = pre_stored_blob {
                if len > UI_TRUNCATE_THRESHOLD_BYTES {
                    event.truncated = Some(glint_protocol::TruncatedField {
                        is_truncated: true,
                        preview: event.preview.clone().unwrap_or_default(),
                        byte_size: len,
                        estimated_tokens: (len as f64 / 3.8).ceil() as u32,
                        blob_hash: h,
                    });
                }
            }
            self.storage.save_mcp_event(&mut event, None)
        } else {
            self.storage.save_mcp_event(&mut event, raw_text.as_deref())
        };

        if let Err(e) = save_res {
            tracing::warn!("Failed saving MCP/ACP event: {}", e);
        } else {
            let _ = self.patch_tx.send(StreamPatch::McpEventAdded { event });
        }
    }

    pub fn ingest_hook_event(&self, mut hook: HookEvent) {
        if hook.session_id.is_none() {
            if let Ok(Some((sid, _))) =
                self.storage
                    .find_recent_turn_for_client(&hook.client, 60_000, hook.ts_ms)
            {
                hook.session_id = Some(sid);
            }
        }
        if let Err(e) = self.storage.save_hook_event(&hook) {
            tracing::warn!("Failed saving hook event: {}", e);
        } else {
            let _ = self.patch_tx.send(StreamPatch::HookEventAdded { event: hook });
        }
    }
}
