use bytes::Bytes;
use glint_protocol::{
    HookEvent, HookEventType, IpcEnvelope, StreamPatch, TapDirection, TapPacket,
};
use glint_proxy::ProxyEngine;
use glint_storage::GlintStorage;
use glint_tree::TreeIndex;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};

async fn spawn_mock_upstream_anthropic() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(|req: Request<Incoming>| async move {
                    let path = req.uri().path().to_string();
                    let _body = req.into_body().collect().await.unwrap().to_bytes();

                    if path == "/mcp-sse" {
                        let resp = r#"{"jsonrpc":"2.0","id":9,"result":{"content":[{"type":"text","text":"remote-mcp-ok"}]}}"#;
                        return Ok::<_, std::convert::Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from(resp)))
                                .unwrap(),
                        );
                    }

                    let sse = concat!(
                        "event: message_start\n",
                        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_e2e\",\"model\":\"claude-3-7-sonnet-20250219\",\"usage\":{\"input_tokens\":400,\"cache_read_input_tokens\":1600,\"cache_creation_input_tokens\":0,\"output_tokens\":1}}}\n\n",
                        "event: content_block_start\n",
                        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                        "event: content_block_delta\n",
                        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello from mock Claude!\"}}\n\n",
                        "event: content_block_stop\n",
                        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                        "event: message_delta\n",
                        "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":12}}\n\n",
                        "event: message_stop\n",
                        "data: {\"type\":\"message_stop\"}\n\n"
                    );

                    Ok(Response::builder()
                        .status(StatusCode::OK)
                        .header("content-type", "text/event-stream")
                        .body(Full::new(Bytes::from(sse)))
                        .unwrap())
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });

    addr
}

#[tokio::test]
async fn test_e2e_reverse_proxy_sse_merkle_tree_and_ipc_mcp_hooks() {
    let upstream_addr = spawn_mock_upstream_anthropic().await;
    let tmp_dir = std::env::temp_dir().join(format!("glint-e2e-{}", uuid::Uuid::new_v4()));
    let storage = Arc::new(GlintStorage::open_in_memory().unwrap());
    let tree = Arc::new(TreeIndex::new());
    let engine = ProxyEngine::new(tmp_dir.clone(), Arc::clone(&storage), Arc::clone(&tree)).unwrap();

    // Point `/proxy/anthropic` to our local mock upstream (verifying custom upstream routing!)
    engine.register_upstream_route(
        "anthropic",
        &format!("http://{upstream_addr}"),
        "claude-code",
    );

    let running = engine
        .start(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            SocketAddr::from(([127, 0, 0, 1], 0)),
        )
        .await
        .unwrap();

    let mut patch_rx = engine.subscribe();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. Send Turn 1 through `/proxy/anthropic/v1/messages`
    let turn1_body = serde_json::json!({
        "model": "claude-3-7-sonnet-20250219",
        "stream": true,
        "system": "You are a helpful Rust assistant.",
        "messages": [
            { "role": "user", "content": "Say hello" }
        ]
    });

    let resp1 = client
        .post(format!(
            "http://{}/proxy/anthropic/v1/messages",
            running.proxy_addr
        ))
        .header("x-glint-client", "claude-code")
        .json(&turn1_body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    let body1_text = resp1.text().await.unwrap();
    assert!(body1_text.contains("Hello from mock Claude!"));

    // Wait for background tee task to finalize Turn 1
    let mut turn1_id = String::new();
    let mut session1_id = String::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok(StreamPatch::TurnMetaUpdated { summary, .. })) =
            tokio::time::timeout(std::time::Duration::from_millis(500), patch_rx.recv()).await
        {
            turn1_id = summary.id;
            session1_id = summary.session_id;
            assert_eq!(summary.usage.input_tokens, 2000); // 400 + 1600 cached
            assert_eq!(summary.usage.cached_input_tokens, 1600);
            assert_eq!(summary.usage.output_tokens, 12);
            break;
        }
    }
    assert!(!turn1_id.is_empty(), "Turn 1 should have finalized and persisted");

    // 2. Send Turn 2 with Turn 1's assistant output in history -> Merkle tree MUST link parent_turn_id = turn1_id!
    let turn2_body = serde_json::json!({
        "model": "claude-3-7-sonnet-20250219",
        "stream": true,
        "system": "You are a helpful Rust assistant.",
        "messages": [
            { "role": "user", "content": "Say hello" },
            { "role": "assistant", "content": "Hello from mock Claude!" },
            { "role": "user", "content": "Now explain Merkle trees." }
        ]
    });
    let resp2 = client
        .post(format!(
            "http://{}/proxy/anthropic/v1/messages",
            running.proxy_addr
        ))
        .header("x-glint-client", "claude-code")
        .json(&turn2_body)
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let _ = resp2.text().await.unwrap();

    let mut turn2_parent: Option<String> = None;
    let mut turn2_session = String::new();
    let deadline2 = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline2 {
        if let Ok(Ok(StreamPatch::TurnMetaUpdated { summary, .. })) =
            tokio::time::timeout(std::time::Duration::from_millis(500), patch_rx.recv()).await
        {
            if summary.id != turn1_id {
                turn2_parent = summary.parent_turn_id;
                turn2_session = summary.session_id;
                break;
            }
        }
    }
    assert_eq!(turn2_session, session1_id, "Turn 2 should inherit session_id via Merkle prefix");
    assert_eq!(
        turn2_parent.as_deref(),
        Some(turn1_id.as_str()),
        "Turn 2 should chain parent_turn_id to Turn 1"
    );

    // 3. Test `/mcp-proxy?target=...` remote HTTP MCP reverse proxy
    let raw_mcp_url = format!("http://{upstream_addr}/mcp-sse");
    let mcp_target = urlencoding::encode(&raw_mcp_url);
    let mcp_resp = client
        .post(format!(
            "http://{}/mcp-proxy?target={}&server=docs&client=claude-code",
            running.proxy_addr, mcp_target
        ))
        .body(r#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"fetch_docs"}}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(mcp_resp.status(), StatusCode::OK);
    assert!(mcp_resp.text().await.unwrap().contains("remote-mcp-ok"));

    // 4. Test loopback TCP IPC (`127.0.0.1:<ipc_port>`) with paired TapPacket + HookEvent
    let mut ipc_conn = TcpStream::connect(running.ipc_addr).await.unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    let req_pkt = IpcEnvelope::Tap(TapPacket {
        ts_ms: now,
        client: "claude-code".into(),
        server: "filesystem".into(),
        direction: TapDirection::ClientToServer,
        protocol: glint_protocol::TapProtocol::Mcp,
        method: Some("tools/call".into()),
        rpc_id: Some(serde_json::json!(77)),
        payload_bytes: 64,
        raw_json: Some(
            r#"{"jsonrpc":"2.0","id":77,"method":"tools/call","params":{"name":"read_file"}}"#.into(),
        ),
        blob_path: None,
    });
    let resp_pkt = IpcEnvelope::Tap(TapPacket {
        ts_ms: now + 45,
        client: "claude-code".into(),
        server: "filesystem".into(),
        direction: TapDirection::ServerToClient,
        protocol: glint_protocol::TapProtocol::Mcp,
        method: None,
        rpc_id: Some(serde_json::json!(77)),
        payload_bytes: 48,
        raw_json: Some(r#"{"jsonrpc":"2.0","id":77,"result":{"ok":true}}"#.into()),
        blob_path: None,
    });
    let hook_env = IpcEnvelope::Hook(HookEvent {
        id: uuid::Uuid::new_v4().to_string(),
        ts_ms: now + 50,
        client: "claude-code".into(),
        event_type: HookEventType::PostToolUse,
        session_id: None,
        workspace_path: Some("/workspace/glint".into()),
        tool_name: Some("read_file".into()),
        tool_call_id: Some("tc_77".into()),
        payload: serde_json::json!({ "ok": true }),
    });
    ipc_conn
        .write_all(req_pkt.to_ndjson_line().unwrap().as_bytes())
        .await
        .unwrap();
    ipc_conn
        .write_all(resp_pkt.to_ndjson_line().unwrap().as_bytes())
        .await
        .unwrap();
    ipc_conn
        .write_all(hook_env.to_ndjson_line().unwrap().as_bytes())
        .await
        .unwrap();
    ipc_conn.flush().await.unwrap();

    tokio::time::sleep(std::time::Duration::from_millis(250)).await;

    let stored_mcps = storage.list_session_mcp_events(&session1_id).unwrap();
    // Should include paired IPC events AND /mcp-proxy events correlated to the active session!
    assert!(
        stored_mcps.iter().any(|m| m.server_name == "filesystem" && m.duration_ms == Some(45)),
        "expected paired 45ms IPC MCP event, got {stored_mcps:?}"
    );
    assert!(
        stored_mcps.iter().any(|m| m.server_name == "docs" && m.tool_name.as_deref() == Some("fetch_docs")),
        "expected /mcp-proxy event, got {stored_mcps:?}"
    );

    let hooks = storage.list_hook_events(Some(&session1_id)).unwrap();
    assert!(hooks.iter().any(|h| h.tool_name.as_deref() == Some("read_file")));

    running.shutdown();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}
