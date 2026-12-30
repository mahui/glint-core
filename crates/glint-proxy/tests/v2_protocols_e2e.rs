use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use glint_protocol::{A2aTaskState, StreamPatch};
use glint_proxy::ProxyEngine;
use glint_storage::GlintStorage;
use glint_tree::TreeIndex;
use http::{Response, StatusCode};
use http_body_util::Full;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMessage;

/// Mock upstream server supporting MCP 2026-07-28 Streamable HTTP SSE, Open Responses v2 compact,
/// A2A v1.0 Signed Agent Card + Task SSE, and AG-UI/A2UI SSE.
async fn spawn_mock_protocol_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(|req: http::Request<hyper::body::Incoming>| async move {
                    let path = req.uri().path().to_string();
                    let resp = match path.as_str() {
                        "/mcp" => {
                            let sse = concat!(
                                "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"resultType\":\"input_required\",\"task\":{\"taskId\":\"task-99\"},\"_meta\":{\"protocolVersion\":\"2026-07-28\",\"traceparent\":\"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01\",\"ui\":{\"resourceUri\":\"ui://analytics/chart\"}}}}\n\n",
                                "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progress\":50}}\n\n"
                            );
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .header("mcp-protocol-version", "2026-07-28")
                                .body(Full::new(Bytes::from(sse)))
                                .unwrap()
                        }
                        "/v1/responses/compact" => {
                            let body = serde_json::json!({
                                "id": "resp_compact_1",
                                "model": "gpt-5.2",
                                "output": [
                                    {"id": "cmp_1", "type": "compaction", "status": "completed", "encrypted_content": "enc_abc"},
                                    {"id": "msg_1", "type": "message", "phase": "final_answer", "status": "completed", "content": [{"type": "output_text", "text": "Compacted 18k -> 3k tokens."}]}
                                ],
                                "usage": {"input_tokens": 18000, "output_tokens": 3000}
                            })
                            .to_string();
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from(body)))
                                .unwrap()
                        }
                        "/.well-known/agent-card.json" => {
                            let card = serde_json::json!({
                                "name": "ResearchCoordinator",
                                "url": "https://research.local/a2a",
                                "signatures": [{"protected": "eyJhbGciOiJFUzI1NiJ9", "signature": "abc123"}]
                            })
                            .to_string();
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .header("a2a-version", "1.0")
                                .body(Full::new(Bytes::from(card)))
                                .unwrap()
                        }
                        "/a2a/stream" => {
                            let sse = concat!(
                                "data: {\"jsonrpc\":\"2.0\",\"id\":\"1\",\"result\":{\"id\":\"task-a2a-7\",\"status\":{\"state\":\"working\"}}}\n\n",
                                "data: {\"jsonrpc\":\"2.0\",\"id\":\"1\",\"result\":{\"id\":\"task-a2a-7\",\"status\":{\"state\":\"completed\"},\"artifacts\":[{\"name\":\"summary.md\"}]}}\n\n"
                            );
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .header("a2a-version", "1.0")
                                .body(Full::new(Bytes::from(sse)))
                                .unwrap()
                        }
                        "/ag-ui/run" => {
                            let sse = concat!(
                                "data: {\"type\":\"RUN_STARTED\",\"threadId\":\"thr-1\",\"runId\":\"run-1\"}\n\n",
                                "data: {\"type\":\"STATE_SNAPSHOT\",\"snapshot\":{\"status\":\"idle\",\"steps\":[]}}\n\n",
                                "data: {\"type\":\"STATE_DELTA\",\"delta\":[{\"op\":\"replace\",\"path\":\"/status\",\"value\":\"running\"},{\"op\":\"add\",\"path\":\"/steps/-\",\"value\":\"fetch\"}]}\n\n",
                                "data: {\"type\":\"INTERRUPT\",\"reason\":\"Confirm deploy\"}\n\n",
                                "data: {\"surfaceUpdate\":{\"surfaceId\":\"card-1\",\"components\":[{\"id\":\"btn\",\"component\":{\"Button\":{\"label\":\"Approve\"}}}]}}\n\n"
                            );
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "text/event-stream")
                                .body(Full::new(Bytes::from(sse)))
                                .unwrap()
                        }
                        _ => Response::builder()
                            .status(StatusCode::NOT_FOUND)
                            .body(Full::new(Bytes::from("{}")))
                            .unwrap(),
                    };
                    Ok::<_, Infallible>(resp)
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });
    addr
}

/// Mock upstream WebSocket server speaking Open Responses v2 frames.
async fn spawn_mock_ws_responses_server() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                if let Some(Ok(WsMessage::Text(_req))) = ws.next().await {
                    let frames = [
                        r#"{"type":"response.output_item.added","item":{"id":"msg_ws_1","type":"message","status":"in_progress","phase":"commentary"}}"#,
                        r#"{"type":"response.output_text.delta","delta":"Hello from WS v2!"}"#,
                        r#"{"type":"response.output_item.done","item":{"id":"msg_ws_1","type":"message","status":"completed","phase":"final_answer"}}"#,
                        r#"{"type":"response.completed","response":{"model":"gpt-5.2","usage":{"input_tokens":50,"output_tokens":12}}}"#,
                    ];
                    for f in frames {
                        let _ = ws.send(WsMessage::Text(f.into())).await;
                    }
                }
            });
        }
    });
    addr
}

#[tokio::test]
async fn test_v2_mcp_streamable_http_open_responses_ws_a2a_agui_and_otlp() {
    let mock_http = spawn_mock_protocol_server().await;
    let mock_ws = spawn_mock_ws_responses_server().await;

    let tmp_dir = std::env::temp_dir().join(format!("glint-v2-e2e-{}", uuid::Uuid::new_v4()));
    let storage = Arc::new(GlintStorage::open_in_memory().unwrap());
    let tree = Arc::new(TreeIndex::new());
    let engine = ProxyEngine::new(tmp_dir.clone(), Arc::clone(&storage), Arc::clone(&tree)).unwrap();
    engine.register_upstream_route("open-responses", &format!("http://{mock_http}"), "test");

    let running = engine
        .start_with_otlp(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            Some("127.0.0.1:0".parse().unwrap()),
        )
        .await
        .unwrap();

    let mut rx = engine.subscribe();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. MCP 2026-07-28 Streamable HTTP incremental SSE
    let mcp_url = format!("http://{mock_http}/mcp");
    let mcp_target = urlencoding::encode(&mcp_url).into_owned();
    let mcp_resp = client
        .post(format!(
            "http://{}/mcp-proxy?target={}&server=analytics&client=claude-code",
            running.proxy_addr, mcp_target
        ))
        .header("mcp-protocol-version", "2026-07-28")
        .body(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"render_chart","_meta":{"traceparent":"00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"}}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(mcp_resp.status(), StatusCode::OK);
    let _ = mcp_resp.text().await.unwrap();

    // 2. Open Responses v2 `/v1/responses/compact`
    let compact_resp = client
        .post(format!(
            "http://{}/proxy/open-responses/v1/responses/compact",
            running.proxy_addr
        ))
        .body(r#"{"model":"gpt-5.2","input":[{"role":"user","content":"compact history"}]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(compact_resp.status(), StatusCode::OK);
    let _ = compact_resp.text().await.unwrap();

    // 3. A2A v1.0 Signed Agent Card + SSE streaming task
    let a2a_card_url = format!("http://{mock_http}/.well-known/agent-card.json");
    let a2a_card_target = urlencoding::encode(&a2a_card_url).into_owned();
    let card_resp = client
        .get(format!(
            "http://{}/a2a-proxy?target={}&agent=ResearchCoordinator",
            running.proxy_addr, a2a_card_target
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(card_resp.status(), StatusCode::OK);
    let _ = card_resp.text().await.unwrap();

    let a2a_stream_url = format!("http://{mock_http}/a2a/stream");
    let a2a_stream_target = urlencoding::encode(&a2a_stream_url).into_owned();
    let stream_resp = client
        .post(format!(
            "http://{}/a2a-proxy?target={}&agent=ResearchCoordinator",
            running.proxy_addr, a2a_stream_target
        ))
        .header("a2a-version", "1.0")
        .body(r#"{"jsonrpc":"2.0","id":"1","method":"message/stream","params":{}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(stream_resp.status(), StatusCode::OK);
    let _ = stream_resp.text().await.unwrap();

    // 4. AG-UI 1.0 + A2UI SSE stream
    let agui_url = format!("http://{mock_http}/ag-ui/run");
    let agui_target = urlencoding::encode(&agui_url).into_owned();
    let agui_resp = client
        .post(format!(
            "http://{}/proxy/ag-ui?target={}",
            running.proxy_addr, agui_target
        ))
        .body(r#"{"threadId":"thr-1","runId":"run-1"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(agui_resp.status(), StatusCode::OK);
    let _ = agui_resp.text().await.unwrap();

    // 5. Open Responses v2 WebSocket Mode transparent Tee proxy
    engine.register_upstream_route("open-responses", &format!("http://{mock_ws}"), "ws-test");
    let ws_url = format!("ws://{}/proxy/open-responses/v1/responses", running.proxy_addr);
    let (mut ws_client, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    ws_client
        .send(WsMessage::Text(
            r#"{"type":"response.create","response":{"model":"gpt-5.2","input":"hello ws"}}"#.into(),
        ))
        .await
        .unwrap();
    let mut ws_received = 0usize;
    while let Some(Ok(WsMessage::Text(t))) = ws_client.next().await {
        ws_received += 1;
        if t.contains("response.completed") {
            break;
        }
    }
    assert_eq!(ws_received, 4);

    // 6. Local OTLP/HTTP JSON receiver (`POST /v1/traces`)
    let otlp_addr = running.otlp_addr.expect("OTLP receiver should bind");
    let otlp_payload = serde_json::json!({
        "resourceSpans": [{
            "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "langgraph-agent"}}]},
            "scopeSpans": [{
                "spans": [{
                    "traceId": "aaaa1111bbbb2222cccc3333dddd4444",
                    "spanId": "1111222233334444",
                    "name": "chat gpt-5.2",
                    "startTimeUnixNano": "1735560000000000000",
                    "endTimeUnixNano": "1735560001000000000",
                    "attributes": [
                        {"key": "gen_ai.operation.name", "value": {"stringValue": "chat"}},
                        {"key": "gen_ai.provider.name", "value": {"stringValue": "openai"}},
                        {"key": "gen_ai.request.model", "value": {"stringValue": "gpt-5.2"}},
                        {"key": "gen_ai.usage.input_tokens", "value": {"intValue": "420"}},
                        {"key": "gen_ai.usage.output_tokens", "value": {"intValue": "80"}}
                    ]
                }]
            }]
        }]
    });
    let otlp_resp = client
        .post(format!("http://{otlp_addr}/v1/traces"))
        .json(&otlp_payload)
        .send()
        .await
        .unwrap();
    assert_eq!(otlp_resp.status(), StatusCode::OK);

    // Give background Tee tasks a moment to flush SQLite writes
    tokio::time::sleep(Duration::from_millis(250)).await;

    // Drain broadcast patches and verify all protocol streams emitted events
    let mut saw_a2a = false;
    let mut saw_agui = false;
    while let Ok(patch) = rx.try_recv() {
        match patch {
            StreamPatch::A2aEventAdded { .. } => saw_a2a = true,
            StreamPatch::AgUiEventAdded { .. } => saw_agui = true,
            _ => {}
        }
    }
    assert!(saw_a2a, "expected A2aEventAdded stream patch");
    assert!(saw_agui, "expected AgUiEventAdded stream patch");

    // Verify persisted MCP 2026-07-28 fields
    let sessions = storage.list_sessions(None, 500).unwrap();
    let mut found_mcp_app = false;
    let mut found_compact_turn = false;
    let mut found_ws_turn = false;
    let mut found_otlp_turn = false;
    let mut found_a2a_signed = false;
    let mut found_a2a_completed = false;
    let mut found_agui_delta = false;
    let mut found_a2ui = false;

    for s in &sessions {
        for m in storage.list_session_mcp_events(&s.id).unwrap() {
            if m.ui_resource_uri.as_deref() == Some("ui://analytics/chart")
                && m.result_type.as_deref() == Some("input_required")
                && m.task_id.as_deref() == Some("task-99")
            {
                found_mcp_app = true;
            }
        }
        for t in storage.list_session_turns(&s.id).unwrap() {
            let full = storage.get_turn(&t.id, false).unwrap().unwrap();
            if full.context_compacted
                && full.protocol_variant.as_deref() == Some("open_responses_compact")
            {
                found_compact_turn = true;
            }
            if full.protocol_variant.as_deref() == Some("open_responses_ws")
                && full.output_message.combined_text().contains("Hello from WS v2!")
            {
                found_ws_turn = true;
            }
            if full.client_name == "langgraph-agent" && full.usage.input_tokens == 420 {
                found_otlp_turn = true;
            }
        }
        for a in storage.list_session_a2a_events(&s.id).unwrap() {
            if a.has_signed_card {
                found_a2a_signed = true;
            }
            if a.task_state == A2aTaskState::Completed && a.artifact_count == 1 {
                found_a2a_completed = true;
            }
        }
        for g in storage.list_session_ag_ui_events(&s.id).unwrap() {
            if g.event_type == "STATE_DELTA" && g.patch_ops_count == 2 {
                found_agui_delta = true;
            }
            if g.is_a2ui {
                found_a2ui = true;
            }
        }
    }

    assert!(found_mcp_app, "expected MCP 2026-07-28 MRTR + task + ui:// event");
    assert!(found_compact_turn, "expected Open Responses v2 compact turn");
    assert!(found_ws_turn, "expected Open Responses v2 WebSocket Tee turn");
    assert!(found_otlp_turn, "expected OTLP /v1/traces ingested turn");
    assert!(found_a2a_signed, "expected A2A Signed Agent Card");
    assert!(found_a2a_completed, "expected A2A Completed Task with artifact");
    assert!(found_agui_delta, "expected AG-UI STATE_DELTA event");
    assert!(found_a2ui, "expected A2UI surfaceUpdate event");

    running.shutdown();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn test_self_built_agent_universal_upstream_and_custom_agent_headers() {
    type RecordedReq = (String, Vec<(String, String)>);
    let seen_headers: Arc<std::sync::Mutex<Vec<RecordedReq>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_headers);

    // Mock OpenAI-compatible third-party gateway (simulating DeepSeek / OpenRouter / vLLM)
    let up_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up_addr = up_listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = up_listener.accept().await else {
                break;
            };
            let seen = Arc::clone(&seen_clone);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let seen = Arc::clone(&seen);
                    async move {
                        use http_body_util::BodyExt;
                        let pq = req
                            .uri()
                            .path_and_query()
                            .map(|x| x.as_str().to_string())
                            .unwrap_or_default();
                        let hdrs: Vec<(String, String)> = req
                            .headers()
                            .iter()
                            .map(|(k, v)| {
                                (
                                    k.as_str().to_ascii_lowercase(),
                                    v.to_str().unwrap_or("").to_string(),
                                )
                            })
                            .collect();
                        seen.lock().unwrap().push((pq, hdrs));
                        let _ = req.into_body().collect().await;

                        let resp_json = serde_json::json!({
                            "id": "chatcmpl-custom-1",
                            "object": "chat.completion",
                            "model": "deepseek-reasoner",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "Hello from custom gateway!" },
                                "finish_reason": "stop"
                            }],
                            "usage": {
                                "prompt_tokens": 120,
                                "completion_tokens": 25,
                                "total_tokens": 145
                            }
                        });
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from(resp_json.to_string())))
                                .unwrap(),
                        )
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });

    let tmp_dir = std::env::temp_dir().join(format!("glint-custom-agent-{}", uuid::Uuid::new_v4()));
    let storage = Arc::new(GlintStorage::open(tmp_dir.join("glint.db")).unwrap());
    let tree = Arc::new(TreeIndex::new());
    let engine = Arc::new(ProxyEngine::new(tmp_dir.clone(), Arc::clone(&storage), tree).unwrap());
    let running = engine
        .start_with_otlp(
            "127.0.0.1:0".parse().unwrap(),
            "127.0.0.1:0".parse().unwrap(),
            None,
        )
        .await
        .unwrap();

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let payload = serde_json::json!({
        "model": "deepseek-reasoner",
        "messages": [{ "role": "user", "content": "Ping custom agent" }]
    });

    // 1. SDK-safe universal path proxy + X-Glint-Agent + X-Glint-Workspace headers
    let r1 = client
        .post(format!(
            "http://{}/proxy/upstream/http/{}/v1/chat/completions",
            running.proxy_addr, up_addr
        ))
        .header("X-Glint-Agent", "my-deepseek-agent")
        .header("X-Glint-Workspace", "/repos/my-agent")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    assert!(r1.text().await.unwrap().contains("Hello from custom gateway!"));

    // 2. Single-env-var `/proxy/agent/{name}/upstream/...` (zero code changes in SDK!)
    let r2 = client
        .post(format!(
            "http://{}/proxy/agent/path-named-bot/upstream/http/{}/v1/chat/completions",
            running.proxy_addr, up_addr
        ))
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);

    // 3. Query param `?target=...&agent=...` (verifies stripping of Glint query params before upstream!)
    let up_base = format!("http://{up_addr}");
    let encoded_up = urlencoding::encode(&up_base);
    let r3 = client
        .post(format!(
            "http://{}/proxy/openai/v1/chat/completions?target={encoded_up}&agent=query-bot&foo=bar",
            running.proxy_addr
        ))
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::OK);

    // 4. Header override `X-Glint-Target` + `X-Glint-Agent`
    let r4 = client
        .post(format!(
            "http://{}/proxy/openai/v1/chat/completions",
            running.proxy_addr
        ))
        .header("X-Glint-Target", format!("http://{up_addr}"))
        .header("X-Glint-Agent", "header-target-bot")
        .json(&payload)
        .send()
        .await
        .unwrap();
    assert_eq!(r4.status(), StatusCode::OK);

    // Allow background persistence tasks to commit
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;

    // Verify upstream NEVER received any internal `x-glint-*` headers or `target`/`agent` query params
    {
        let recorded = seen_headers.lock().unwrap();
        assert_eq!(recorded.len(), 4);
        for (pq, hdrs) in recorded.iter() {
            assert!(
                !pq.contains("target=") && !pq.contains("agent="),
                "upstream URI leaked glint query param: {pq}"
            );
            assert!(
                !hdrs.iter().any(|(k, _)| k.starts_with("x-glint-")),
                "upstream received leaked x-glint-* header: {hdrs:?}"
            );
        }
        assert_eq!(recorded[2].0, "/v1/chat/completions?foo=bar");
    }

    // Verify all 4 custom agents were captured with distinct client_name & workspace_path
    let sessions = storage.list_sessions(None, 500).unwrap();
    let names: Vec<String> = sessions.iter().map(|s| s.client_name.clone()).collect();
    assert!(names.contains(&"my-deepseek-agent".to_string()), "got {names:?}");
    assert!(names.contains(&"path-named-bot".to_string()), "got {names:?}");
    assert!(names.contains(&"query-bot".to_string()), "got {names:?}");
    assert!(names.contains(&"header-target-bot".to_string()), "got {names:?}");

    let deepseek_sess = sessions
        .iter()
        .find(|s| s.client_name == "my-deepseek-agent")
        .unwrap();
    assert_eq!(
        deepseek_sess.workspace_path.as_deref(),
        Some("/repos/my-agent")
    );

    running.shutdown();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}
