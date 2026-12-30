use bytes::Bytes;
use glint_protocol::{
    ContentBlock, Provider, ReplayBatchEvent, Role, UnifiedMessage, UnifiedTurn,
};
use glint_replay::{ReplayManager, ReplayRequest, ReplayTarget};
use glint_storage::GlintStorage;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

async fn spawn_mock_replay_targets() -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let bodies_clone = Arc::clone(&captured_bodies);

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let cap = Arc::clone(&bodies_clone);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        let path = req.uri().path().to_string();
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        cap.lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&body).into_owned());

                        if path.contains("slow") {
                            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                        }

                        if path.contains("/messages") {
                            let sse = concat!(
                                "event: message_start\n",
                                "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-3-7-sonnet-20250219\",\"usage\":{\"input_tokens\":120,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0,\"output_tokens\":1}}}\n\n",
                                "event: content_block_start\n",
                                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                                "event: content_block_delta\n",
                                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Anthropic mocked reply\"}}\n\n",
                                "event: message_delta\n",
                                "data: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":6}}\n\n",
                                "event: message_stop\n",
                                "data: {\"type\":\"message_stop\"}\n\n"
                            );
                            return Ok::<_, std::convert::Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header("content-type", "text/event-stream")
                                    .body(Full::new(Bytes::from(sse)))
                                    .unwrap(),
                            );
                        }

                        let openai_sse = concat!(
                            "data: {\"model\":\"gpt-4.1\",\"choices\":[{\"delta\":{\"content\":\"OpenAI mocked reply\"}}]}\n\n",
                            "data: {\"model\":\"gpt-4.1\",\"choices\":[],\"usage\":{\"prompt_tokens\":110,\"completion_tokens\":5}}\n\n",
                            "data: [DONE]\n\n"
                        );
                        Ok(Response::builder()
                            .status(StatusCode::OK)
                            .header("content-type", "text/event-stream")
                            .body(Full::new(Bytes::from(openai_sse)))
                            .unwrap())
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });

    (addr, captured_bodies)
}

#[tokio::test]
async fn test_e2e_concurrent_multi_model_replay_with_mock_tool_mute_and_cancel() {
    let (mock_addr, captured_bodies) = spawn_mock_replay_targets().await;
    let storage = Arc::new(GlintStorage::open_in_memory().unwrap());

    // Persist a source turn containing a noisy message + bloated tool result
    let mut source = UnifiedTurn::new(Provider::Anthropic, "claude-3-7-sonnet-20250219");
    source.session_id = "sess-replay-e2e".into();
    source.system_blocks = vec![ContentBlock::text("You are an engineer.")];
    source.input_messages = vec![
        UnifiedMessage::text(Role::User, "SHOULD_BE_MUTED_OLD_NOISE"),
        UnifiedMessage::new(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_call_id: "tc_dirty_html".into(),
                name: Some("fetch_page".into()),
                content: "HUGE_DIRTY_HTML_40KB".repeat(100),
                is_error: false,
                cache_control: None,
                truncated: None,
            }],
        ),
    ];
    storage.save_turn(&source).unwrap();

    let manager = Arc::new(ReplayManager::new(Arc::clone(&storage)));
    let mut mock_tools = HashMap::new();
    mock_tools.insert("tc_dirty_html".into(), "CLEAN_MOCKED_SUMMARY_200B".into());

    let req = ReplayRequest {
        job_id: "job-fanout-1".into(),
        source_turn_id: source.id.clone(),
        system_blocks: None,
        input_messages: None,
        tools: None,
        mock_tool_results: mock_tools,
        muted_indices: vec![0],
        targets: vec![
            ReplayTarget {
                target_id: "t-anthropic".into(),
                provider: Provider::Anthropic,
                model: "claude-3-7-sonnet-20250219".into(),
                base_url: Some(format!("http://{mock_addr}")),
                api_key: Some("test-key".into()),
                extra_headers: HashMap::new(),
                max_tokens: Some(256),
                temperature: None,
            },
            ReplayTarget {
                target_id: "t-openai".into(),
                provider: Provider::OpenAI,
                model: "gpt-4.1".into(),
                base_url: Some(format!("http://{mock_addr}")),
                api_key: Some("test-key".into()),
                extra_headers: HashMap::new(),
                max_tokens: Some(256),
                temperature: None,
            },
        ],
    };

    let (tx, mut rx) = mpsc::channel(64);
    manager.start_replay(req, tx).unwrap();

    let mut completed_models = Vec::new();
    while let Some(ev) = rx.recv().await {
        if let ReplayBatchEvent::Completed { turn, .. } = ev {
            assert!(turn.is_replay);
            completed_models.push(turn.model);
        }
    }
    completed_models.sort();
    assert_eq!(
        completed_models,
        vec!["claude-3-7-sonnet-20250219", "gpt-4.1"]
    );

    // Verify both upstream requests received the mocked tool result AND skipped the muted message!
    let bodies = captured_bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    for b in &bodies {
        assert!(b.contains("CLEAN_MOCKED_SUMMARY_200B"), "missing mock in {b}");
        assert!(!b.contains("HUGE_DIRTY_HTML_40KB"), "dirty html leaked in {b}");
        assert!(!b.contains("SHOULD_BE_MUTED_OLD_NOISE"), "muted msg leaked in {b}");
    }

    // Verify CancellationToken immediately aborts a hanging upstream request
    let cancel_req = ReplayRequest {
        job_id: "job-cancel-1".into(),
        source_turn_id: source.id,
        system_blocks: None,
        input_messages: None,
        tools: None,
        mock_tool_results: HashMap::new(),
        muted_indices: vec![],
        targets: vec![ReplayTarget {
            target_id: "t-slow".into(),
            provider: Provider::OpenAI,
            model: "gpt-4.1".into(),
            base_url: Some(format!("http://{mock_addr}/slow")),
            api_key: Some("test".into()),
            extra_headers: HashMap::new(),
            max_tokens: None,
            temperature: None,
        }],
    };
    let (tx2, mut rx2) = mpsc::channel(16);
    manager.start_replay(cancel_req, tx2).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    assert!(manager.cancel_job("job-cancel-1"));

    let mut saw_cancelled = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(std::time::Duration::from_millis(300), rx2.recv()).await {
            Ok(Some(ReplayBatchEvent::Cancelled { job_id })) if job_id == "job-cancel-1" => {
                saw_cancelled = true;
                break;
            }
            Ok(None) => break,
            _ => {}
        }
    }
    assert!(saw_cancelled, "expected immediate CancellationToken abort event");
}
