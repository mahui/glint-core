use dashmap::DashMap;
use futures::StreamExt;
use glint_adapters::{
    build_unified_turn, create_stream_parser, parse_non_streaming_response,
    serialize_replay_request, ParsedRequest,
};
use glint_protocol::{
    ContentBlock, Provider, ReplayBatchEvent, ToolDefinition, UnifiedMessage, UnifiedTurn,
};
use glint_storage::GlintStorage;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use thiserror::Error;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Error)]
pub enum ReplayError {
    #[error("storage error: {0}")]
    Storage(#[from] glint_storage::StorageError),
    #[error("turn not found: {0}")]
    TurnNotFound(String),
    #[error("no replay target models specified")]
    NoTargets,
    #[error("http error: {0}")]
    Http(String),
}

/// Target model configuration for concurrent multi-model replay fan-out.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplayTarget {
    pub target_id: String,
    pub provider: Provider,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default)]
    pub extra_headers: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
}

/// User modifications applied before replaying a captured turn (spec §5.3).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplayRequest {
    pub job_id: String,
    pub source_turn_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_blocks: Option<Vec<ContentBlock>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_messages: Option<Vec<UnifiedMessage>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolDefinition>>,
    /// Map of `tool_call_id -> mocked_result_content` replacing verbose/broken tool results.
    #[serde(default)]
    pub mock_tool_results: HashMap<String, String>,
    /// Indices of historical messages to mute (skip before sending).
    #[serde(default)]
    pub muted_indices: Vec<usize>,
    pub targets: Vec<ReplayTarget>,
}

/// Multi-model concurrent replay fan-out manager with instant `CancellationToken` stop-loss (spec §3.6).
pub struct ReplayManager {
    pub active_jobs: DashMap<String, CancellationToken>,
    pub http_client: reqwest::Client,
    storage: Arc<GlintStorage>,
}

impl ReplayManager {
    pub fn new(storage: Arc<GlintStorage>) -> Self {
        let http_client = reqwest::Client::builder()
            .no_proxy()
            .use_rustls_tls()
            .build()
            .expect("failed to construct replay reqwest client");
        Self {
            active_jobs: DashMap::new(),
            http_client,
            storage,
        }
    }

    /// Immediately cancel all upstream HTTP streams belonging to `job_id` to stop token spend.
    pub fn cancel_job(&self, job_id: &str) -> bool {
        if let Some((_, token)) = self.active_jobs.remove(job_id) {
            token.cancel();
            true
        } else {
            false
        }
    }

    /// Cancel every active replay job (e.g. when Replay window closes).
    pub fn cancel_all(&self) {
        let keys: Vec<String> = self.active_jobs.iter().map(|r| r.key().clone()).collect();
        for k in keys {
            self.cancel_job(&k);
        }
    }

    /// Launch concurrent fan-out replay across all `req.targets`, streaming `ReplayBatchEvent` over `event_tx`.
    pub fn start_replay(
        self: &Arc<Self>,
        req: ReplayRequest,
        event_tx: mpsc::Sender<ReplayBatchEvent>,
    ) -> Result<String, ReplayError> {
        if req.targets.is_empty() {
            return Err(ReplayError::NoTargets);
        }

        // Load full un-truncated source turn from SQLite+Zstd
        let source_turn = self
            .storage
            .get_turn(&req.source_turn_id, false)?
            .ok_or_else(|| ReplayError::TurnNotFound(req.source_turn_id.clone()))?;

        let system_blocks = req
            .system_blocks
            .unwrap_or_else(|| source_turn.system_blocks.clone());
        let tools = req.tools.unwrap_or_else(|| source_turn.tools.clone());
        let mut input_messages = req
            .input_messages
            .unwrap_or_else(|| source_turn.input_messages.clone());

        // Apply muted indices
        for idx in &req.muted_indices {
            if let Some(m) = input_messages.get_mut(*idx) {
                m.muted = true;
            }
        }

        // Apply Mock Tool Results (spec §5.3)
        if !req.mock_tool_results.is_empty() {
            for msg in &mut input_messages {
                for block in &mut msg.blocks {
                    if let ContentBlock::ToolResult {
                        tool_call_id,
                        content,
                        truncated,
                        ..
                    } = block
                    {
                        if let Some(mocked) = req.mock_tool_results.get(tool_call_id) {
                            *content = mocked.clone();
                            *truncated = None;
                        }
                    }
                }
            }
        }

        let job_id = if req.job_id.is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            req.job_id.clone()
        };

        let token = CancellationToken::new();
        self.active_jobs.insert(job_id.clone(), token.clone());

        let manager = Arc::clone(self);
        let job_id_clone = job_id.clone();

        tokio::spawn(async move {
            let mut handles = Vec::with_capacity(req.targets.len());
            for target in req.targets {
                let mgr = Arc::clone(&manager);
                let src = source_turn.clone();
                let sys = system_blocks.clone();
                let tls = tools.clone();
                let msgs = input_messages.clone();
                let tx = event_tx.clone();
                let tok = token.clone();
                let jid = job_id_clone.clone();

                handles.push(tokio::spawn(async move {
                    mgr.run_single_target(jid, src, sys, tls, msgs, target, tx, tok)
                        .await;
                }));
            }

            for h in handles {
                let _ = h.await;
            }
            if token.is_cancelled() {
                let _ = event_tx
                    .send(ReplayBatchEvent::Cancelled {
                        job_id: job_id_clone.clone(),
                    })
                    .await;
            }
            manager.active_jobs.remove(&job_id_clone);
        });

        Ok(job_id)
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_single_target(
        &self,
        job_id: String,
        source_turn: UnifiedTurn,
        system_blocks: Vec<ContentBlock>,
        tools: Vec<ToolDefinition>,
        input_messages: Vec<UnifiedMessage>,
        target: ReplayTarget,
        event_tx: mpsc::Sender<ReplayBatchEvent>,
        token: CancellationToken,
    ) {
        let _ = event_tx
            .send(ReplayBatchEvent::Started {
                job_id: job_id.clone(),
                target_id: target.target_id.clone(),
                provider: target.provider,
                model: target.model.clone(),
            })
            .await;

        let started = Instant::now();
        let body_json = serialize_replay_request(
            target.provider,
            &target.model,
            &system_blocks,
            &tools,
            &input_messages,
            target.max_tokens,
            target.temperature,
            true,
        );

        let (endpoint_url, path_for_parser) = resolve_target_endpoint(&target);
        let mut req_builder = self
            .http_client
            .post(&endpoint_url)
            .header("content-type", "application/json");

        // Automatically strip stale headers (Content-Length, Host, etc.) and apply fresh auth headers (spec §3.6)
        let api_key = target
            .api_key
            .clone()
            .or_else(|| env_api_key_for_provider(target.provider));

        match target.provider {
            Provider::OpenAI => {
                if let Some(k) = &api_key {
                    req_builder = req_builder.header("authorization", format!("Bearer {k}"));
                }
            }
            Provider::Anthropic => {
                if let Some(k) = &api_key {
                    req_builder = req_builder.header("x-api-key", k);
                }
                req_builder = req_builder.header("anthropic-version", "2023-06-01");
            }
            Provider::Gemini => {
                if let Some(k) = &api_key {
                    req_builder = req_builder.header("x-goog-api-key", k);
                }
            }
            Provider::Ollama => {}
        }

        for (k, v) in &target.extra_headers {
            let kl = k.to_ascii_lowercase();
            if matches!(
                kl.as_str(),
                "content-length" | "host" | "transfer-encoding" | "connection" | "accept-encoding"
            ) {
                continue;
            }
            req_builder = req_builder.header(k, v);
        }

        req_builder = req_builder.json(&body_json);

        let resp = tokio::select! {
            _ = token.cancelled() => return,
            r = req_builder.send() => match r {
                Ok(resp) => resp,
                Err(e) => {
                    let _ = event_tx.send(ReplayBatchEvent::Error {
                        job_id,
                        target_id: target.target_id,
                        message: format!("Network error calling {}: {}", endpoint_url, e),
                    }).await;
                    return;
                }
            }
        };

        let status = resp.status();
        let status_u16 = status.as_u16();
        let is_stream = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(|ct| {
                let l = ct.to_ascii_lowercase();
                l.contains("text/event-stream") || l.contains("application/x-ndjson")
            })
            .unwrap_or(status_u16 < 400);

        let mut ttft_ms: Option<u64> = None;
        let finished = if is_stream && status_u16 < 400 {
            let mut parser = create_stream_parser(
                target.provider,
                &path_for_parser,
                input_messages.len(),
            );
            let mut stream = resp.bytes_stream();
            loop {
                tokio::select! {
                    _ = token.cancelled() => {
                        // Drop stream immediately to abort upstream connection & save tokens!
                        return;
                    }
                    item = stream.next() => {
                        match item {
                            Some(Ok(chunk)) => {
                                for d in parser.feed(&chunk) {
                                    if d.has_content && ttft_ms.is_none() {
                                        ttft_ms = Some(started.elapsed().as_millis() as u64);
                                    }
                                    if !d.text_delta.is_empty() || !d.thinking_delta.is_empty() {
                                        let _ = event_tx.send(ReplayBatchEvent::Delta {
                                            job_id: job_id.clone(),
                                            target_id: target.target_id.clone(),
                                            text_delta: d.text_delta,
                                            thinking_delta: d.thinking_delta,
                                            ttft_ms,
                                            elapsed_ms: started.elapsed().as_millis() as u64,
                                        }).await;
                                    }
                                }
                            }
                            Some(Err(e)) => {
                                let _ = event_tx.send(ReplayBatchEvent::Error {
                                    job_id,
                                    target_id: target.target_id,
                                    message: format!("Stream read error: {e}"),
                                }).await;
                                return;
                            }
                            None => break,
                        }
                    }
                }
            }
            parser.finish()
        } else {
            let bytes = tokio::select! {
                _ = token.cancelled() => return,
                b = resp.bytes() => match b {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = event_tx.send(ReplayBatchEvent::Error {
                            job_id,
                            target_id: target.target_id,
                            message: e.to_string(),
                        }).await;
                        return;
                    }
                }
            };
            ttft_ms = Some(started.elapsed().as_millis() as u64);
            if status_u16 >= 400 {
                let err_body = String::from_utf8_lossy(&bytes).into_owned();
                let _ = event_tx
                    .send(ReplayBatchEvent::Error {
                        job_id,
                        target_id: target.target_id,
                        message: format!("HTTP {status_u16}: {err_body}"),
                    })
                    .await;
                return;
            }
            match parse_non_streaming_response(
                target.provider,
                &path_for_parser,
                &bytes,
                input_messages.len(),
            ) {
                Ok(f) => f,
                Err(e) => {
                    let _ = event_tx
                        .send(ReplayBatchEvent::Error {
                            job_id,
                            target_id: target.target_id,
                            message: e.to_string(),
                        })
                        .await;
                    return;
                }
            }
        };

        let total_ms = started.elapsed().as_millis() as u64;
        let active_msgs: Vec<UnifiedMessage> = input_messages
            .into_iter()
            .filter(|m| !m.muted)
            .collect();
        let pseudo_req = ParsedRequest {
            provider: target.provider,
            model: target.model.clone(),
            system_blocks,
            tools,
            tools_schema_tokens: source_turn.tools_schema_tokens,
            system_tokens: source_turn.system_tokens,
            input_messages: active_msgs,
            is_streaming: true,
            turn_index_hint: 0,
            protocol_variant: None,
            is_compaction: false,
        };

        let mut replay_turn = build_unified_turn(
            &pseudo_req,
            finished,
            ttft_ms.unwrap_or(total_ms),
            total_ms,
            status_u16,
        );
        replay_turn.session_id = source_turn.session_id.clone();
        replay_turn.parent_turn_id = source_turn.parent_turn_id.clone().or(Some(source_turn.id));
        replay_turn.is_replay = true;
        replay_turn.client_name = source_turn.client_name;
        replay_turn.workspace_path = source_turn.workspace_path;

        let _ = self.storage.save_turn(&replay_turn);

        let _ = event_tx
            .send(ReplayBatchEvent::Completed {
                job_id,
                target_id: target.target_id,
                turn: Box::new(replay_turn),
            })
            .await;
    }
}

fn resolve_target_endpoint(target: &ReplayTarget) -> (String, String) {
    let custom_base = target
        .base_url
        .as_deref()
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty());

    match target.provider {
        Provider::OpenAI => {
            let base = custom_base.unwrap_or("https://api.openai.com");
            let path = if base.ends_with("/v1") {
                "/chat/completions"
            } else {
                "/v1/chat/completions"
            };
            (format!("{base}{path}"), path.to_string())
        }
        Provider::Anthropic => {
            let base = custom_base.unwrap_or("https://api.anthropic.com");
            let path = if base.ends_with("/v1") {
                "/messages"
            } else {
                "/v1/messages"
            };
            (format!("{base}{path}"), path.to_string())
        }
        Provider::Gemini => {
            let base = custom_base.unwrap_or("https://generativelanguage.googleapis.com");
            let path = format!("/v1beta/models/{}:streamGenerateContent?alt=sse", target.model);
            (format!("{base}{path}"), path)
        }
        Provider::Ollama => {
            let base = custom_base.unwrap_or("http://127.0.0.1:11434");
            let path = "/api/chat";
            (format!("{base}{path}"), path.to_string())
        }
    }
}

fn env_api_key_for_provider(provider: Provider) -> Option<String> {
    let var = match provider {
        Provider::OpenAI => "OPENAI_API_KEY",
        Provider::Anthropic => "ANTHROPIC_API_KEY",
        Provider::Gemini => "GEMINI_API_KEY",
        Provider::Ollama => return None,
    };
    std::env::var(var).ok().filter(|s| !s.is_empty())
}
