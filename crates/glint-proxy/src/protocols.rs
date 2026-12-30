use crate::ipc::extract_mcp_metadata;
use crate::{full_body, infer_client_from_headers, json_response, ProxyEngine};
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use glint_adapters::{
    build_unified_turn, openai::OpenAiResponsesStreamParser, parse_request, StreamParser,
};
use glint_protocol::{
    inspect_auth_and_protocol_headers, lint_mcp_payload_security, A2aEvent, A2aTaskState,
    AgUiEvent, HttpMetadata, McpEvent, Provider, SessionSummary, StreamPatch, TapDirection,
    TapProtocol, TurnSummary, UnifiedUsage,
};
use http::{HeaderMap, HeaderName, HeaderValue, Request, Response, StatusCode};
use http_body_util::{combinators::BoxBody, BodyExt, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role as WsRole;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::WebSocketStream;

/// Check if an incoming HTTP request asks for an RFC 6455 WebSocket upgrade.
pub fn is_websocket_upgrade(req: &Request<Incoming>) -> bool {
    let has_upgrade_hdr = req
        .headers()
        .get("upgrade")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);
    let has_ws_key = req.headers().contains_key("sec-websocket-key");
    has_upgrade_hdr && has_ws_key
}

/// Transparent Open Responses v2 WebSocket Tee Proxy (`wss://` or `ws://`).
/// Forwards every WebSocket frame immediately with zero buffering while reconstructing
/// Open Responses turns (`response.create` -> `response.output_text.delta` -> `response.completed`).
pub async fn handle_websocket_proxy(
    engine: Arc<ProxyEngine>,
    req: Request<Incoming>,
    target_http_url: String,
    client_hint: Option<String>,
) -> Response<BoxBody<Bytes, std::io::Error>> {
    let Some(ws_key) = req
        .headers()
        .get("sec-websocket-key")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
    else {
        return json_response(
            StatusCode::BAD_REQUEST,
            r#"{"error":"missing Sec-WebSocket-Key"}"#,
        );
    };

    let accept_key = derive_accept_key(ws_key.as_bytes());
    let subprotocol = req
        .headers()
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let client_name = crate::extract_glint_agent_header(req.headers())
        .or(client_hint)
        .unwrap_or_else(|| infer_client_from_headers(req.headers()));

    // Convert http(s):// to ws(s)://
    let ws_target = if let Some(rest) = target_http_url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = target_http_url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        target_http_url.clone()
    };

    let mut req_headers_map = BTreeMap::new();
    let mut upstream_req_builder = http::Request::builder()
        .method("GET")
        .uri(&ws_target)
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", generate_key());

    if let Ok(parsed_url) = url::Url::parse(&ws_target) {
        if let Some(host) = parsed_url.host_str() {
            let host_hdr = match parsed_url.port() {
                Some(p) => format!("{host}:{p}"),
                None => host.to_string(),
            };
            upstream_req_builder = upstream_req_builder.header("host", host_hdr);
        }
    }

    for (name, val) in req.headers().iter() {
        let lower = name.as_str().to_ascii_lowercase();
        if let Ok(v) = val.to_str() {
            req_headers_map.insert(name.as_str().to_string(), v.to_string());
        }
        if lower.starts_with("x-glint-")
            || matches!(
                lower.as_str(),
                "host"
                    | "connection"
                    | "upgrade"
                    | "sec-websocket-key"
                    | "sec-websocket-version"
                    | "sec-websocket-extensions"
                    | "content-length"
            )
        {
            continue;
        }
        upstream_req_builder = upstream_req_builder.header(name.as_str(), val.as_bytes());
    }

    let upstream_ws_req = match upstream_req_builder.body(()) {
        Ok(r) => r,
        Err(e) => {
            return json_response(
                StatusCode::BAD_GATEWAY,
                &format!(r#"{{"error":"failed building ws upstream request: {e}"}}"#),
            );
        }
    };

    // Connect upstream WebSocket before confirming 101 to downstream client
    let (upstream_ws, upstream_resp) =
        match tokio_tungstenite::connect_async(upstream_ws_req).await {
            Ok(pair) => pair,
            Err(e) => {
                return json_response(
                    StatusCode::BAD_GATEWAY,
                    &format!(r#"{{"error":"upstream websocket connect failed: {e}"}}"#),
                );
            }
        };

    let mut resp_headers_map = BTreeMap::new();
    for (k, v) in upstream_resp.headers().iter() {
        if let Ok(vs) = v.to_str() {
            resp_headers_map.insert(k.as_str().to_string(), vs.to_string());
        }
    }

    let upstream_proto = upstream_resp
        .headers()
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .or(subprotocol);

    tokio::spawn(async move {
        let upgraded = match hyper::upgrade::on(req).await {
            Ok(u) => u,
            Err(e) => {
                tracing::debug!("WebSocket upgrade failed: {}", e);
                return;
            }
        };

        let client_ws =
            WebSocketStream::from_raw_socket(TokioIo::new(upgraded), WsRole::Server, None).await;
        let (mut client_sink, mut client_stream) = client_ws.split();
        let (mut up_sink, mut up_stream) = upstream_ws.split();

        let (tee_tx, mut tee_rx) = mpsc::channel::<(bool, String)>(384);
        let c2s_tx = tee_tx.clone();
        let s2c_tx = tee_tx;

        // Background Open Responses v2 WebSocket Tee Parser
        let eng_tee = Arc::clone(&engine);
        let url_owned = ws_target.clone();
        let client_owned = client_name.clone();
        tokio::spawn(async move {
            struct ActiveWsTurn {
                turn_id: String,
                created_at_ms: i64,
                started: Instant,
                ttft_ms: Option<u64>,
                parsed: glint_adapters::ParsedRequest,
                resolution: glint_tree::PrefixResolution,
                raw_req_hash: Option<String>,
                parser: OpenAiResponsesStreamParser,
                raw_frames: Vec<String>,
            }

            let mut active: Option<ActiveWsTurn> = None;

            let finalize_turn = |eng: &Arc<ProxyEngine>,
                                 act: ActiveWsTurn,
                                 req_hdrs: &BTreeMap<String, String>,
                                 resp_hdrs: &BTreeMap<String, String>,
                                 ws_url: &str,
                                 client_label: &str| {
                let total_ms = act.started.elapsed().as_millis() as u64;
                let final_ttft = act.ttft_ms.unwrap_or(total_ms);
                let finished = Box::new(act.parser).finish();
                let sse_count = finished.sse_event_count;
                let sse_preview = if finished.sse_events_preview.is_empty() {
                    None
                } else {
                    Some(finished.sse_events_preview.clone())
                };

                let mut turn =
                    build_unified_turn(&act.parsed, finished, final_ttft, total_ms, 101);
                turn.id = act.turn_id.clone();
                turn.session_id = act.resolution.session_id.clone();
                turn.parent_turn_id = act.resolution.parent_turn_id.clone();
                turn.context_compacted = act.resolution.context_compacted;
                turn.client_name = client_label.to_string();
                turn.created_at_ms = act.created_at_ms;
                turn.prefix_hash = Some(act.resolution.prefix_hash_hex.clone());
                turn.protocol_variant = Some("open_responses_ws".to_string());
                turn.raw_request_blob_hash = act.raw_req_hash;
                let raw_joined = act.raw_frames.join("\n");
                turn.raw_response_blob_hash = eng.storage.put_blob(raw_joined.as_bytes()).ok();
                turn.http_meta = Some(HttpMetadata {
                    method: "WS".to_string(),
                    url: ws_url.to_string(),
                    status_code: 101,
                    request_headers: req_hdrs.clone(),
                    response_headers: resp_hdrs.clone(),
                    is_streaming: true,
                    sse_event_count: sse_count,
                    sse_events_preview: sse_preview,
                });

                let now_ms = chrono::Utc::now().timestamp_millis();
                if !turn.has_error {
                    let end_hash = eng.tree.record_completion(
                        &act.resolution,
                        client_label,
                        &turn.id,
                        &turn.output_message,
                        now_ms,
                    );
                    turn.end_hash = Some(end_hash);
                }

                if let Ok((summary, session)) = eng.storage.save_turn(&turn) {
                    let _ = eng
                        .patch_tx
                        .send(StreamPatch::TurnMetaUpdated { summary, session });
                }
            };

            while let Some((is_c2s, text)) = tee_rx.recv().await {
                if is_c2s {
                    if let Ok(v) = serde_json::from_str::<Value>(&text) {
                        let ev_type = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        if ev_type == "response.create" || v.get("input").is_some() {
                            if let Some(prev) = active.take() {
                                finalize_turn(
                                    &eng_tee,
                                    prev,
                                    &req_headers_map,
                                    &resp_headers_map,
                                    &url_owned,
                                    &client_owned,
                                );
                            }
                            let payload_bytes = if let Some(inner) = v.get("response") {
                                serde_json::to_vec(inner)
                                    .unwrap_or_else(|_| text.as_bytes().to_vec())
                            } else {
                                text.as_bytes().to_vec()
                            };
                            if let Ok(mut parsed) =
                                parse_request(Provider::OpenAI, "/v1/responses", &payload_bytes)
                            {
                                parsed.protocol_variant = Some("open_responses_ws".to_string());
                                let now_ms = chrono::Utc::now().timestamp_millis();
                                let resolution = eng_tee.tree.resolve_prefix(
                                    &client_owned,
                                    &parsed.system_blocks,
                                    &parsed.input_messages,
                                    now_ms,
                                );
                                let turn_id = uuid::Uuid::new_v4().to_string();
                                let raw_req_hash = eng_tee.storage.put_blob(&payload_bytes).ok();
                                let preview = parsed
                                    .input_messages
                                    .iter()
                                    .rev()
                                    .find(|m| m.role == glint_protocol::Role::User)
                                    .map(|m| {
                                        glint_protocol::truncate_utf8_preview(
                                            m.combined_text().trim(),
                                            96,
                                        )
                                    })
                                    .unwrap_or_else(|| parsed.model.clone());
                                let start_summary = TurnSummary {
                                    id: turn_id.clone(),
                                    session_id: resolution.session_id.clone(),
                                    parent_turn_id: resolution.parent_turn_id.clone(),
                                    is_replay: false,
                                    context_compacted: resolution.context_compacted,
                                    provider: Provider::OpenAI,
                                    model: parsed.model.clone(),
                                    ttft_ms: 0,
                                    total_ms: 0,
                                    tps: 0.0,
                                    tools_schema_tokens: parsed.tools_schema_tokens,
                                    system_tokens: parsed.system_tokens,
                                    usage: UnifiedUsage::default(),
                                    cost_usd: 0.0,
                                    status_code: 101,
                                    has_error: false,
                                    created_at_ms: now_ms,
                                    preview,
                                    token_spike: false,
                                    culprit_message_index: None,
                                    is_streaming: true,
                                    security_alert_count: 0,
                                };
                                let start_session = SessionSummary {
                                    id: resolution.session_id.clone(),
                                    client_name: client_owned.clone(),
                                    workspace_path: None,
                                    started_at_ms: now_ms,
                                    updated_at_ms: now_ms,
                                    total_cost_usd: 0.0,
                                    turn_count: 1,
                                    mcp_event_count: 0,
                                };
                                let _ = eng_tee.storage.upsert_session(&start_session);
                                let _ = eng_tee.patch_tx.send(StreamPatch::TurnStarted {
                                    summary: start_summary,
                                    session: start_session,
                                });
                                active = Some(ActiveWsTurn {
                                    turn_id,
                                    created_at_ms: now_ms,
                                    started: Instant::now(),
                                    ttft_ms: None,
                                    parsed,
                                    resolution,
                                    raw_req_hash,
                                    parser: OpenAiResponsesStreamParser::new(),
                                    raw_frames: Vec::new(),
                                });
                            }
                        }
                    }
                } else if let Some(act) = active.as_mut() {
                    if act.raw_frames.len() < 4096 {
                        act.raw_frames.push(text.clone());
                    }
                    if let Some(d) = act.parser.process_json_frame(&text) {
                        if d.has_content && act.ttft_ms.is_none() {
                            act.ttft_ms = Some(act.started.elapsed().as_millis() as u64);
                        }
                        if !d.text_delta.is_empty()
                            || !d.thinking_delta.is_empty()
                            || d.tool_call_name.is_some()
                        {
                            let _ = eng_tee.patch_tx.send(StreamPatch::TurnDelta {
                                turn_id: act.turn_id.clone(),
                                session_id: act.resolution.session_id.clone(),
                                text_delta: d.text_delta,
                                thinking_delta: d.thinking_delta,
                                tool_call_name: d.tool_call_name,
                                ttft_ms: act.ttft_ms,
                            });
                        }
                    }
                    let is_terminal = serde_json::from_str::<Value>(&text)
                        .ok()
                        .and_then(|v| {
                            v.get("type")
                                .and_then(|t| t.as_str())
                                .map(|s| s.to_string())
                        })
                        .map(|t| {
                            matches!(
                                t.as_str(),
                                "response.completed"
                                    | "response.failed"
                                    | "response.incomplete"
                                    | "error"
                            )
                        })
                        .unwrap_or(false);
                    if is_terminal {
                        if let Some(done) = active.take() {
                            finalize_turn(
                                &eng_tee,
                                done,
                                &req_headers_map,
                                &resp_headers_map,
                                &url_owned,
                                &client_owned,
                            );
                        }
                    }
                }
            }

            if let Some(rem) = active.take() {
                finalize_turn(
                    &eng_tee,
                    rem,
                    &req_headers_map,
                    &resp_headers_map,
                    &url_owned,
                    &client_owned,
                );
            }
        });

        let c2s_fwd = async move {
            while let Some(Ok(msg)) = client_stream.next().await {
                if let WsMessage::Text(ref t) = msg {
                    let _ = c2s_tx.try_send((true, t.to_string()));
                }
                if up_sink.send(msg).await.is_err() {
                    break;
                }
            }
        };

        let s2c_fwd = async move {
            while let Some(Ok(msg)) = up_stream.next().await {
                if let WsMessage::Text(ref t) = msg {
                    let _ = s2c_tx.try_send((false, t.to_string()));
                }
                if client_sink.send(msg).await.is_err() {
                    break;
                }
            }
        };

        tokio::select! {
            _ = c2s_fwd => {}
            _ = s2c_fwd => {}
        }
    });

    let mut resp_builder = Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header("upgrade", "websocket")
        .header("connection", "Upgrade")
        .header("sec-websocket-accept", accept_key);
    if let Some(proto) = upstream_proto {
        resp_builder = resp_builder.header("sec-websocket-protocol", proto);
    }
    resp_builder.body(full_body(Bytes::new())).unwrap()
}

/// Incremental SSE event parser for long-lived Streamable HTTP (MCP 2026-07-28, A2A v1.0, AG-UI).
#[derive(Default)]
pub struct IncrementalSseFramer {
    buf: String,
    current_event: Option<String>,
    current_data: Vec<String>,
}

impl IncrementalSseFramer {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<(Option<String>, String)> {
        self.buf.push_str(&String::from_utf8_lossy(chunk));
        let mut out = Vec::new();
        while let Some(pos) = self.buf.find('\n') {
            let line = self.buf[..pos].trim_end_matches('\r').to_string();
            self.buf.drain(..=pos);
            if line.is_empty() {
                if !self.current_data.is_empty() {
                    out.push((self.current_event.take(), self.current_data.join("\n")));
                    self.current_data.clear();
                } else {
                    self.current_event = None;
                }
                continue;
            }
            if let Some(ev) = line.strip_prefix("event:") {
                self.current_event = Some(ev.trim().to_string());
            } else if let Some(d) = line.strip_prefix("data:") {
                self.current_data.push(d.trim_start().to_string());
            }
        }
        out
    }

    pub fn flush(&mut self) -> Vec<(Option<String>, String)> {
        if !self.buf.trim().is_empty() {
            let rem = std::mem::take(&mut self.buf);
            if let Some(d) = rem.trim().strip_prefix("data:") {
                self.current_data.push(d.trim_start().to_string());
            }
        }
        if !self.current_data.is_empty() {
            let ev = self.current_event.take();
            let data = self.current_data.join("\n");
            self.current_data.clear();
            vec![(ev, data)]
        } else {
            Vec::new()
        }
    }
}

/// Upgraded MCP 2026-07-28 Stateless + Streamable HTTP reverse proxy:
/// `/mcp-proxy?target=<encoded_url>&server=<name>&client=<name>`
/// Emits each SSE JSON-RPC frame incrementally in real time, extracts `_meta`, `traceparent`,
/// MRTR `resultType`, `tasks`, MCP Apps `ui://`, and OAuth 2.1 / RFC 9728 401 diagnostics.
pub async fn handle_mcp_reverse_proxy(
    engine: Arc<ProxyEngine>,
    req: Request<Incoming>,
) -> Response<BoxBody<Bytes, std::io::Error>> {
    let (target_url, server_name, query_client) =
        match parse_target_query(req.uri().query(), "remote-mcp", "antigravity") {
            Some(v) => v,
            None => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    r#"{"error":"missing ?target=<encoded_url> query parameter"}"#,
                );
            }
        };
    let client_name = crate::extract_glint_agent_header(req.headers()).unwrap_or(query_client);

    let started = Instant::now();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let method = req.method().clone();
    let headers = req.headers().clone();
    let header_proto_ver = headers
        .get("mcp-protocol-version")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let header_traceparent = headers
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let body_bytes = match req.into_body().collect().await {
        Ok(b) => b.to_bytes(),
        Err(e) => {
            return json_response(
                StatusCode::BAD_GATEWAY,
                &format!(r#"{{"error":"failed reading mcp body: {e}"}}"#),
            );
        }
    };

    let parsed_req = serde_json::from_slice::<Value>(&body_bytes).ok();
    let req_meta = extract_mcp_metadata(parsed_req.as_ref(), TapProtocol::Mcp);
    let effective_traceparent = req_meta.traceparent.clone().or(header_traceparent);
    let effective_proto_ver = req_meta.mcp_protocol_version.clone().or(header_proto_ver);

    let trace_link = effective_traceparent
        .as_deref()
        .and_then(|tp| engine.storage.find_turn_by_traceparent(tp).ok().flatten());
    let recent = trace_link.or_else(|| {
        engine
            .storage
            .find_recent_turn_for_client(&client_name, 30_000, now_ms)
            .ok()
            .flatten()
            .map(|(s, t)| (s, Some(t)))
    });
    let (session_id, linked_turn_id) =
        recent.unwrap_or_else(|| (format!("mcp-{client_name}-{server_name}"), None));

    if !body_bytes.is_empty() {
        let raw = String::from_utf8_lossy(&body_bytes).into_owned();
        let mut ev = McpEvent {
            id: uuid::Uuid::new_v4().to_string(),
            session_id: session_id.clone(),
            linked_turn_id: linked_turn_id.clone(),
            client_name: client_name.clone(),
            server_name: server_name.clone(),
            direction: TapDirection::ClientToServer,
            method: req_meta
                .method
                .clone()
                .unwrap_or_else(|| method.to_string()),
            tool_name: req_meta.tool_name.clone(),
            rpc_id: req_meta.rpc_id.clone(),
            duration_ms: None,
            payload_bytes: body_bytes.len(),
            is_error: false,
            timestamp_ms: now_ms,
            raw_blob_hash: None,
            preview: Some(glint_protocol::truncate_utf8_preview(&raw, 240)),
            truncated: None,
            protocol: TapProtocol::Mcp,
            traceparent: effective_traceparent.clone(),
            mcp_protocol_version: effective_proto_ver.clone(),
            result_type: req_meta.result_type.clone(),
            task_id: req_meta.task_id.clone(),
            ui_resource_uri: req_meta.ui_resource_uri.clone(),
        };
        if engine.storage.save_mcp_event(&mut ev, Some(&raw)).is_ok() {
            let _ = engine.patch_tx.send(StreamPatch::McpEventAdded { event: ev });
        }
    }

    let mut upstream = engine.http_client.request(method, &target_url);
    for (name, val) in headers.iter() {
        let n = name.as_str().to_ascii_lowercase();
        if n.starts_with("x-glint-")
            || matches!(
                n.as_str(),
                "host" | "connection" | "content-length" | "transfer-encoding"
            )
        {
            continue;
        }
        upstream = upstream.header(name.as_str(), val.as_bytes());
    }
    if !body_bytes.is_empty() {
        upstream = upstream.body(body_bytes);
    }

    let resp = match upstream.send().await {
        Ok(r) => r,
        Err(e) => {
            return json_response(
                StatusCode::BAD_GATEWAY,
                &format!(r#"{{"error":"remote mcp upstream failed: {e}"}}"#),
            );
        }
    };

    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let is_sse = resp_headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.to_ascii_lowercase().contains("text/event-stream"))
        .unwrap_or(false);
    let resp_proto_ver = resp_headers
        .get("mcp-protocol-version")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .or(effective_proto_ver);

    let mut resp_hdr_map = BTreeMap::new();
    let mut builder = Response::builder().status(status);
    for (name, val) in resp_headers.iter() {
        let n = name.as_str().to_ascii_lowercase();
        if let Ok(v) = val.to_str() {
            resp_hdr_map.insert(name.as_str().to_string(), v.to_string());
        }
        if matches!(n.as_str(), "connection" | "transfer-encoding" | "content-length") {
            continue;
        }
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(name.as_str().as_bytes()),
            HeaderValue::from_bytes(val.as_bytes()),
        ) {
            builder = builder.header(hn, hv);
        }
    }

    // Diagnose OAuth 2.1 / RFC 9728 / SEP-835 401/403 challenges immediately
    let auth_insights =
        inspect_auth_and_protocol_headers(status.as_u16(), &BTreeMap::new(), &resp_hdr_map);

    let (down_tx, down_rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(64);
    let (tee_tx, mut tee_rx) = mpsc::channel::<Bytes>(256);
    let mut stream = resp.bytes_stream();
    tokio::spawn(async move {
        while let Some(item) = stream.next().await {
            match item {
                Ok(chunk) => {
                    let _ = tee_tx.try_send(chunk.clone());
                    if down_tx.send(Ok(Frame::data(chunk))).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = down_tx
                        .send(Err(std::io::Error::other(e)))
                        .await;
                    break;
                }
            }
        }
    });

    let eng = Arc::clone(&engine);
    let req_method_name = req_meta.method;
    let req_tool_name = req_meta.tool_name;
    let req_rpc_id = req_meta.rpc_id;

    tokio::spawn(async move {
        if is_sse {
            // Incremental Streamable HTTP SSE frame emission (supports long-lived subscriptions/listen!)
            let mut framer = IncrementalSseFramer::default();
            let emit_frame = |data: String| {
                let trimmed = data.trim();
                if trimmed.is_empty() || trimmed == "[DONE]" {
                    return;
                }
                let parsed = serde_json::from_str::<Value>(trimmed).ok();
                let meta = extract_mcp_metadata(parsed.as_ref(), TapProtocol::Mcp);
                let dur = started.elapsed().as_millis() as u64;
                let method_label = meta.method.clone().unwrap_or_else(|| {
                    format!(
                        "{} (sse)",
                        req_method_name.as_deref().unwrap_or("mcp.stream")
                    )
                });
                let mut ev = McpEvent {
                    id: uuid::Uuid::new_v4().to_string(),
                    session_id: session_id.clone(),
                    linked_turn_id: linked_turn_id.clone(),
                    client_name: client_name.clone(),
                    server_name: server_name.clone(),
                    direction: TapDirection::ServerToClient,
                    method: method_label,
                    tool_name: meta.tool_name.or_else(|| req_tool_name.clone()),
                    rpc_id: meta.rpc_id.or_else(|| req_rpc_id.clone()),
                    duration_ms: Some(dur),
                    payload_bytes: trimmed.len(),
                    is_error: status.as_u16() >= 400 || meta.is_error,
                    timestamp_ms: chrono::Utc::now().timestamp_millis(),
                    raw_blob_hash: None,
                    preview: Some(glint_protocol::truncate_utf8_preview(trimmed, 240)),
                    truncated: None,
                    protocol: TapProtocol::Mcp,
                    traceparent: meta.traceparent.or_else(|| effective_traceparent.clone()),
                    mcp_protocol_version: meta.mcp_protocol_version.or_else(|| resp_proto_ver.clone()),
                    result_type: meta.result_type,
                    task_id: meta.task_id,
                    ui_resource_uri: meta.ui_resource_uri,
                };
                for f in lint_mcp_payload_security(&ev, trimmed) {
                    tracing::warn!("[OWASP {}] {} ({})", f.owasp_code, f.title, f.location);
                }
                if eng.storage.save_mcp_event(&mut ev, Some(trimmed)).is_ok() {
                    let _ = eng.patch_tx.send(StreamPatch::McpEventAdded { event: ev });
                }
            };

            while let Some(chunk) = tee_rx.recv().await {
                for (_, data) in framer.push(&chunk) {
                    emit_frame(data);
                }
            }
            for (_, data) in framer.flush() {
                emit_frame(data);
            }
        } else {
            let mut acc = Vec::new();
            while let Some(chunk) = tee_rx.recv().await {
                if acc.len() < 2 * 1024 * 1024 {
                    acc.extend_from_slice(&chunk);
                }
            }
            let raw = if acc.is_empty() && !auth_insights.is_empty() {
                serde_json::to_string(&auth_insights).unwrap_or_default()
            } else {
                String::from_utf8_lossy(&acc).into_owned()
            };
            if !raw.is_empty() || status.as_u16() >= 400 {
                let parsed = serde_json::from_str::<Value>(&raw).ok();
                let meta = extract_mcp_metadata(parsed.as_ref(), TapProtocol::Mcp);
                let dur = started.elapsed().as_millis() as u64;
                let auth_hint = auth_insights
                    .first()
                    .map(|i| format!(" [{}]", i.summary))
                    .unwrap_or_default();
                let method_label = format!(
                    "{} (response){}",
                    req_method_name.unwrap_or_else(|| "mcp.http".into()),
                    auth_hint
                );
                let mut ev = McpEvent {
                    id: uuid::Uuid::new_v4().to_string(),
                    session_id,
                    linked_turn_id,
                    client_name,
                    server_name,
                    direction: TapDirection::ServerToClient,
                    method: method_label,
                    tool_name: meta.tool_name.or(req_tool_name),
                    rpc_id: meta.rpc_id.or(req_rpc_id),
                    duration_ms: Some(dur),
                    payload_bytes: raw.len(),
                    is_error: status.as_u16() >= 400 || meta.is_error,
                    timestamp_ms: chrono::Utc::now().timestamp_millis(),
                    raw_blob_hash: None,
                    preview: Some(glint_protocol::truncate_utf8_preview(&raw, 240)),
                    truncated: None,
                    protocol: TapProtocol::Mcp,
                    traceparent: meta.traceparent.or(effective_traceparent),
                    mcp_protocol_version: meta.mcp_protocol_version.or(resp_proto_ver),
                    result_type: meta.result_type,
                    task_id: meta.task_id,
                    ui_resource_uri: meta.ui_resource_uri,
                };
                for f in lint_mcp_payload_security(&ev, &raw) {
                    tracing::warn!("[OWASP {}] {} ({})", f.owasp_code, f.title, f.location);
                }
                if eng.storage.save_mcp_event(&mut ev, Some(&raw)).is_ok() {
                    let _ = eng.patch_tx.send(StreamPatch::McpEventAdded { event: ev });
                }
            }
        }
    });

    builder
        .body(BoxBody::new(StreamBody::new(ReceiverStream::new(down_rx))))
        .unwrap()
}

/// Detect whether an arbitrary HTTP request is an A2A v1.0 horizontal multi-agent call.
pub fn is_a2a_request(path: &str, headers: &HeaderMap) -> bool {
    headers.contains_key("a2a-version")
        || path.ends_with("/.well-known/agent-card.json")
        || path.ends_with("/.well-known/agent.json")
}

/// A2A v1.0 horizontal multi-agent reverse proxy: `/a2a-proxy?target=<encoded_url>` (or auto-routed).
/// Captures Signed Agent Cards (JWS check), 8-state Task lifecycle, Artifacts, and SSE streams.
pub async fn handle_a2a_proxy(
    engine: Arc<ProxyEngine>,
    req: Request<Incoming>,
    override_target: Option<String>,
) -> Response<BoxBody<Bytes, std::io::Error>> {
    let (target_url, agent_hint, query_client) = if let Some(t) = override_target {
        (t, None, infer_client_from_headers(req.headers()))
    } else {
        match parse_target_query(req.uri().query(), "a2a-agent", "glint-agent") {
            Some((t, a, c)) => (t, Some(a), c),
            None => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    r#"{"error":"missing ?target=<encoded_url> query parameter"}"#,
                );
            }
        }
    };
    let client_name = crate::extract_glint_agent_header(req.headers()).unwrap_or(query_client);

    let started = Instant::now();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let method = req.method().clone();
    let headers = req.headers().clone();
    let a2a_version = headers
        .get("a2a-version")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let traceparent = headers
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let body_bytes = match req.into_body().collect().await {
        Ok(b) => b.to_bytes(),
        Err(e) => {
            return json_response(
                StatusCode::BAD_GATEWAY,
                &format!(r#"{{"error":"failed reading a2a body: {e}"}}"#),
            );
        }
    };

    let req_val = serde_json::from_slice::<Value>(&body_bytes).ok();
    let req_op = req_val
        .as_ref()
        .and_then(|v| v.get("method").and_then(|m| m.as_str()).map(|s| s.to_string()))
        .unwrap_or_else(|| {
            if target_url.contains("agent-card.json") || target_url.contains("agent.json") {
                "agent_card".to_string()
            } else {
                format!(
                    "{} {}",
                    method.as_str(),
                    target_url.split('/').next_back().unwrap_or("a2a")
                )
            }
        });

    let trace_link = traceparent
        .as_deref()
        .and_then(|tp| engine.storage.find_turn_by_traceparent(tp).ok().flatten());
    let recent = trace_link.or_else(|| {
        engine
            .storage
            .find_recent_turn_for_client(&client_name, 30_000, now_ms)
            .ok()
            .flatten()
            .map(|(s, t)| (s, Some(t)))
    });
    let (session_id, linked_turn_id) =
        recent.unwrap_or_else(|| (format!("a2a-{}", agent_hint.as_deref().unwrap_or("remote")), None));

    let mut upstream = engine.http_client.request(method, &target_url);
    for (name, val) in headers.iter() {
        let n = name.as_str().to_ascii_lowercase();
        if n.starts_with("x-glint-")
            || matches!(
                n.as_str(),
                "host" | "connection" | "content-length" | "transfer-encoding"
            )
        {
            continue;
        }
        upstream = upstream.header(name.as_str(), val.as_bytes());
    }
    if !body_bytes.is_empty() {
        upstream = upstream.body(body_bytes);
    }

    let resp = match upstream.send().await {
        Ok(r) => r,
        Err(e) => {
            return json_response(
                StatusCode::BAD_GATEWAY,
                &format!(r#"{{"error":"remote a2a upstream failed: {e}"}}"#),
            );
        }
    };

    let status = resp.status();
    let is_sse = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.to_ascii_lowercase().contains("text/event-stream"))
        .unwrap_or(false);
    let resp_a2a_ver = resp
        .headers()
        .get("a2a-version")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .or(a2a_version);

    let mut builder = Response::builder().status(status);
    for (name, val) in resp.headers().iter() {
        let n = name.as_str().to_ascii_lowercase();
        if matches!(n.as_str(), "connection" | "transfer-encoding" | "content-length") {
            continue;
        }
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(name.as_str().as_bytes()),
            HeaderValue::from_bytes(val.as_bytes()),
        ) {
            builder = builder.header(hn, hv);
        }
    }

    let (down_tx, down_rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(64);
    let (tee_tx, mut tee_rx) = mpsc::channel::<Bytes>(256);
    let mut stream = resp.bytes_stream();
    tokio::spawn(async move {
        while let Some(item) = stream.next().await {
            match item {
                Ok(chunk) => {
                    let _ = tee_tx.try_send(chunk.clone());
                    if down_tx.send(Ok(Frame::data(chunk))).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = down_tx
                        .send(Err(std::io::Error::other(e)))
                        .await;
                    break;
                }
            }
        }
    });

    let eng = Arc::clone(&engine);
    tokio::spawn(async move {
        let persist_a2a_payload = |raw: &str| {
            let parsed = serde_json::from_str::<Value>(raw).ok();
            let result_obj = parsed
                .as_ref()
                .and_then(|v| v.get("result"))
                .or(parsed.as_ref());

            let agent_name = result_obj
                .and_then(|v| v.get("name").and_then(|n| n.as_str()))
                .map(|s| s.to_string())
                .or_else(|| agent_hint.clone());
            let task_id = result_obj
                .and_then(|v| {
                    v.get("id")
                        .or_else(|| v.get("taskId"))
                        .or_else(|| v.pointer("/task/id"))
                })
                .and_then(|x| x.as_str())
                .map(|s| s.to_string());
            let state_str = result_obj
                .and_then(|v| {
                    v.pointer("/status/state")
                        .or_else(|| v.pointer("/task/status/state"))
                        .or_else(|| v.get("state"))
                })
                .and_then(|x| x.as_str())
                .unwrap_or(if req_op == "agent_card" {
                    "completed"
                } else {
                    "unknown"
                });
            let has_signed_card = result_obj
                .map(|v| {
                    v.get("signatures").and_then(|s| s.as_array()).map(|a| !a.is_empty()).unwrap_or(false)
                        || v.get("signature").is_some()
                })
                .unwrap_or(false);
            let artifact_count = result_obj
                .and_then(|v| {
                    v.get("artifacts")
                        .or_else(|| v.pointer("/task/artifacts"))
                        .and_then(|a| a.as_array())
                        .map(|a| a.len() as u32)
                })
                .unwrap_or_else(|| {
                    if result_obj.and_then(|v| v.get("artifact")).is_some() {
                        1
                    } else {
                        0
                    }
                });

            let is_err = status.as_u16() >= 400
                || parsed.as_ref().and_then(|v| v.get("error")).is_some()
                || matches!(
                    A2aTaskState::parse_loose(state_str),
                    A2aTaskState::Failed | A2aTaskState::Rejected
                );

            let mut ev = A2aEvent {
                id: uuid::Uuid::new_v4().to_string(),
                session_id: session_id.clone(),
                linked_turn_id: linked_turn_id.clone(),
                remote_agent_url: target_url.clone(),
                agent_name,
                a2a_version: resp_a2a_ver.clone().or_else(|| Some("1.0".to_string())),
                operation: req_op.clone(),
                task_id,
                task_state: A2aTaskState::parse_loose(state_str),
                has_signed_card,
                artifact_count,
                duration_ms: Some(started.elapsed().as_millis() as u64),
                payload_bytes: raw.len(),
                is_error: is_err,
                timestamp_ms: chrono::Utc::now().timestamp_millis(),
                preview: Some(glint_protocol::truncate_utf8_preview(raw, 240)),
                raw_blob_hash: None,
            };
            if eng.storage.save_a2a_event(&mut ev, Some(raw)).is_ok() {
                let _ = eng.patch_tx.send(StreamPatch::A2aEventAdded { event: ev });
            }
        };

        if is_sse {
            let mut framer = IncrementalSseFramer::default();
            while let Some(chunk) = tee_rx.recv().await {
                for (_, data) in framer.push(&chunk) {
                    let t = data.trim();
                    if !t.is_empty() && t != "[DONE]" {
                        persist_a2a_payload(t);
                    }
                }
            }
            for (_, data) in framer.flush() {
                let t = data.trim();
                if !t.is_empty() && t != "[DONE]" {
                    persist_a2a_payload(t);
                }
            }
        } else {
            let mut acc = Vec::new();
            while let Some(chunk) = tee_rx.recv().await {
                if acc.len() < 2 * 1024 * 1024 {
                    acc.extend_from_slice(&chunk);
                }
            }
            if !acc.is_empty() {
                let raw = String::from_utf8_lossy(&acc);
                persist_a2a_payload(&raw);
            }
        }
    });

    builder
        .body(BoxBody::new(StreamBody::new(ReceiverStream::new(down_rx))))
        .unwrap()
}

/// AG-UI 1.0 & A2UI frontend protocol SSE inspector: `/proxy/ag-ui?target=<encoded_url>`.
/// Captures `RUN_STARTED`, `STATE_SNAPSHOT`, `STATE_DELTA` (RFC 6902 JSON Patch),
/// HITL `INTERRUPT`, and A2UI `surfaceUpdate`/`beginRendering` frames in real time.
pub async fn handle_ag_ui_proxy(
    engine: Arc<ProxyEngine>,
    req: Request<Incoming>,
) -> Response<BoxBody<Bytes, std::io::Error>> {
    let (target_url, _, query_client) =
        match parse_target_query(req.uri().query(), "ag-ui", "ag-ui") {
            Some(v) => v,
            None => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    r#"{"error":"missing ?target=<encoded_url> query parameter"}"#,
                );
            }
        };
    let client_name = crate::extract_glint_agent_header(req.headers()).unwrap_or(query_client);

    let now_ms = chrono::Utc::now().timestamp_millis();
    let method = req.method().clone();
    let headers = req.headers().clone();
    let body_bytes = match req.into_body().collect().await {
        Ok(b) => b.to_bytes(),
        Err(e) => {
            return json_response(
                StatusCode::BAD_GATEWAY,
                &format!(r#"{{"error":"failed reading ag-ui body: {e}"}}"#),
            );
        }
    };

    let req_json = serde_json::from_slice::<Value>(&body_bytes).ok();
    let req_thread_id = req_json
        .as_ref()
        .and_then(|v| v.get("threadId").or_else(|| v.get("thread_id")))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());
    let req_run_id = req_json
        .as_ref()
        .and_then(|v| v.get("runId").or_else(|| v.get("run_id")))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());

    let recent = engine
        .storage
        .find_recent_turn_for_client(&client_name, 30_000, now_ms)
        .ok()
        .flatten();
    let session_id = req_thread_id
        .clone()
        .map(|t| format!("agui-{t}"))
        .or_else(|| recent.map(|(s, _)| s))
        .unwrap_or_else(|| format!("agui-{}", uuid::Uuid::new_v4()));

    let mut upstream = engine.http_client.request(method, &target_url);
    for (name, val) in headers.iter() {
        let n = name.as_str().to_ascii_lowercase();
        if n.starts_with("x-glint-")
            || matches!(
                n.as_str(),
                "host" | "connection" | "content-length" | "transfer-encoding"
            )
        {
            continue;
        }
        upstream = upstream.header(name.as_str(), val.as_bytes());
    }
    if !body_bytes.is_empty() {
        upstream = upstream.body(body_bytes);
    }

    let resp = match upstream.send().await {
        Ok(r) => r,
        Err(e) => {
            return json_response(
                StatusCode::BAD_GATEWAY,
                &format!(r#"{{"error":"remote ag-ui upstream failed: {e}"}}"#),
            );
        }
    };

    let status = resp.status();
    let mut builder = Response::builder().status(status);
    for (name, val) in resp.headers().iter() {
        let n = name.as_str().to_ascii_lowercase();
        if matches!(n.as_str(), "connection" | "transfer-encoding" | "content-length") {
            continue;
        }
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(name.as_str().as_bytes()),
            HeaderValue::from_bytes(val.as_bytes()),
        ) {
            builder = builder.header(hn, hv);
        }
    }

    let (down_tx, down_rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(64);
    let (tee_tx, mut tee_rx) = mpsc::channel::<Bytes>(256);
    let mut stream = resp.bytes_stream();
    tokio::spawn(async move {
        while let Some(item) = stream.next().await {
            match item {
                Ok(chunk) => {
                    let _ = tee_tx.try_send(chunk.clone());
                    if down_tx.send(Ok(Frame::data(chunk))).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = down_tx
                        .send(Err(std::io::Error::other(e)))
                        .await;
                    break;
                }
            }
        }
    });

    let eng = Arc::clone(&engine);
    tokio::spawn(async move {
        let mut framer = IncrementalSseFramer::default();
        let emit_ag_ui = |data: &str| {
            let trimmed = data.trim();
            if trimmed.is_empty() || trimmed == "[DONE]" {
                return;
            }
            let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                return;
            };
            let is_a2ui = val.get("surfaceUpdate").is_some()
                || val.get("beginRendering").is_some()
                || val.get("dataModelUpdate").is_some()
                || val.get("deleteSurface").is_some()
                || val
                    .get("type")
                    .and_then(|t| t.as_str())
                    .map(|t| t.to_ascii_uppercase().contains("A2UI"))
                    .unwrap_or(false);

            let event_type = val
                .get("type")
                .and_then(|t| t.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    if val.get("surfaceUpdate").is_some() {
                        "A2UI_SURFACE_UPDATE".to_string()
                    } else if val.get("beginRendering").is_some() {
                        "A2UI_BEGIN_RENDERING".to_string()
                    } else if val.get("dataModelUpdate").is_some() {
                        "A2UI_DATA_MODEL_UPDATE".to_string()
                    } else {
                        "AG_UI_EVENT".to_string()
                    }
                });

            let is_interrupt = event_type.eq_ignore_ascii_case("INTERRUPT")
                || val
                    .get("outcome")
                    .and_then(|o| o.as_str())
                    .map(|o| o.eq_ignore_ascii_case("interrupt"))
                    .unwrap_or(false);

            let patch_ops_count = val
                .get("delta")
                .and_then(|d| d.as_array())
                .map(|a| a.len() as u32)
                .unwrap_or(0);

            let run_id = val
                .get("runId")
                .or_else(|| val.get("run_id"))
                .and_then(|x| x.as_str())
                .map(|s| s.to_string())
                .or_else(|| req_run_id.clone());
            let thread_id = val
                .get("threadId")
                .or_else(|| val.get("thread_id"))
                .and_then(|x| x.as_str())
                .map(|s| s.to_string())
                .or_else(|| req_thread_id.clone());

            let preview = if patch_ops_count > 0 {
                Some(format!("{event_type} ({patch_ops_count} JSON Patch ops)"))
            } else if is_interrupt {
                Some(format!("HITL INTERRUPT: {}", glint_protocol::truncate_utf8_preview(trimmed, 160)))
            } else if is_a2ui {
                Some(format!("A2UI Surface: {}", glint_protocol::truncate_utf8_preview(trimmed, 160)))
            } else {
                Some(glint_protocol::truncate_utf8_preview(trimmed, 180))
            };

            let ev = AgUiEvent {
                id: uuid::Uuid::new_v4().to_string(),
                session_id: session_id.clone(),
                run_id,
                thread_id,
                event_type,
                is_a2ui,
                is_interrupt,
                patch_ops_count,
                timestamp_ms: chrono::Utc::now().timestamp_millis(),
                payload_bytes: trimmed.len(),
                preview,
                payload_json: Some(val),
            };
            if eng.storage.save_ag_ui_event(&ev).is_ok() {
                let _ = eng.patch_tx.send(StreamPatch::AgUiEventAdded { event: ev });
            }
        };

        while let Some(chunk) = tee_rx.recv().await {
            for (_, data) in framer.push(&chunk) {
                emit_ag_ui(&data);
            }
        }
        for (_, data) in framer.flush() {
            emit_ag_ui(&data);
        }
    });

    builder
        .body(BoxBody::new(StreamBody::new(ReceiverStream::new(down_rx))))
        .unwrap()
}

fn parse_target_query(
    query: Option<&str>,
    default_server: &str,
    default_client: &str,
) -> Option<(String, String, String)> {
    let query = query.unwrap_or("");
    let mut target: Option<String> = None;
    let mut server = default_server.to_string();
    let mut client = default_client.to_string();
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            let decoded = urlencoding::decode(v)
                .map(|s| s.into_owned())
                .unwrap_or_else(|_| v.to_string());
            match k {
                "target" => target = Some(decoded),
                "server" | "agent" => server = decoded,
                "client" => client = decoded,
                _ => {}
            }
        }
    }
    target.map(|t| (t, server, client))
}
