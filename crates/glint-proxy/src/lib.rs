pub mod ca;
pub mod ipc;
pub mod otlp;
pub mod protocols;
pub mod sni;

use bytes::Bytes;
use ca::CertificateAuthority;
use dashmap::DashMap;
use futures::StreamExt;
use glint_adapters::{
    build_unified_turn, create_stream_parser, detect_provider, parse_non_streaming_response,
    parse_request,
};
use glint_protocol::{
    HttpMetadata, Provider, SessionSummary, StreamPatch, TurnSummary, UnifiedUsage,
};
use glint_storage::GlintStorage;
use glint_tree::TreeIndex;
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Uri};
use http_body_util::{combinators::BoxBody, BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use ipc::IpcServer;
use otlp::OtlpServer;
use sni::{parse_client_hello_sni, SniAllowlist};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};
use tokio_rustls::TlsAcceptor;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_PROXY_PORT: u16 = 9090;
pub const DEFAULT_IPC_PORT: u16 = 9091;
pub const DEFAULT_OTLP_PORT: u16 = otlp::DEFAULT_OTLP_PORT;

#[derive(Debug, Error)]
pub enum ProxyError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("ca error: {0}")]
    Ca(#[from] ca::CaError),
    #[error("http error: {0}")]
    Http(String),
}

#[derive(Debug, Clone)]
pub struct ProxyConfig {
    pub proxy_addr: SocketAddr,
    pub ipc_addr: SocketAddr,
    pub otlp_addr: Option<SocketAddr>,
    pub glint_dir: PathBuf,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            proxy_addr: SocketAddr::from(([127, 0, 0, 1], DEFAULT_PROXY_PORT)),
            ipc_addr: SocketAddr::from(([127, 0, 0, 1], DEFAULT_IPC_PORT)),
            otlp_addr: Some(SocketAddr::from(([127, 0, 0, 1], DEFAULT_OTLP_PORT))),
            glint_dir: ca::default_glint_dir(),
        }
    }
}

/// Shared runtime context for the Glint proxy, IPC, and OTLP engine.
pub struct ProxyEngine {
    pub ca: Arc<CertificateAuthority>,
    pub sni: Arc<SniAllowlist>,
    pub tree: Arc<TreeIndex>,
    pub storage: Arc<GlintStorage>,
    pub patch_tx: broadcast::Sender<StreamPatch>,
    /// Internal upstream routing table preserving 3rd-party relay base URLs (spec §4.3).
    /// Keys: "anthropic", "openai", "open-responses", "gemini", "ollama", or custom route keys.
    pub upstream_routes: Arc<DashMap<String, String>>,
    pub(crate) http_client: reqwest::Client,
}

/// Running handle returned by `ProxyEngine::start` / `ProxyEngine::start_with_otlp`.
pub struct RunningProxy {
    pub proxy_addr: SocketAddr,
    pub ipc_addr: SocketAddr,
    pub otlp_addr: Option<SocketAddr>,
    pub cancel: CancellationToken,
}

impl RunningProxy {
    pub fn shutdown(&self) {
        self.cancel.cancel();
    }
}

impl ProxyEngine {
    pub fn new(
        glint_dir: PathBuf,
        storage: Arc<GlintStorage>,
        tree: Arc<TreeIndex>,
    ) -> Result<Arc<Self>, ProxyError> {
        let ca = Arc::new(CertificateAuthority::load_or_generate(&glint_dir)?);
        let (patch_tx, _) = broadcast::channel(2048);

        let upstream_routes = Arc::new(DashMap::new());
        upstream_routes.insert("anthropic".into(), "https://api.anthropic.com".into());
        upstream_routes.insert("openai".into(), "https://api.openai.com".into());
        upstream_routes.insert("open-responses".into(), "https://api.openai.com".into());
        upstream_routes.insert(
            "gemini".into(),
            "https://generativelanguage.googleapis.com".into(),
        );
        upstream_routes.insert("ollama".into(), "http://127.0.0.1:11434".into());

        // Hydrate saved third-party upstream routes from SQLite
        if let Ok(saved_routes) = storage.list_upstream_routes() {
            for r in saved_routes {
                upstream_routes.insert(r.route_key, r.target_base_url);
            }
        }

        // Hydrate Merkle tree from recent SQLite turns
        if let Ok(hashes) = storage.recent_end_hashes(5_000) {
            for (end_hash, turn_id, session_id, ts) in hashes {
                tree.hydrate_end_hash(&end_hash, turn_id, session_id, ts);
            }
        }

        // IMPORTANT: Disable automatic response decompression so SSE/HTTP streams pass byte-for-byte
        // unless we explicitly request identity for capture. `no_proxy()` prevents proxy loops!
        let http_client = reqwest::Client::builder()
            .no_proxy()
            .use_rustls_tls()
            .build()
            .map_err(|e| ProxyError::Http(e.to_string()))?;

        Ok(Arc::new(Self {
            ca,
            sni: Arc::new(SniAllowlist::new()),
            tree,
            storage,
            patch_tx,
            upstream_routes,
            http_client,
        }))
    }

    pub fn subscribe(&self) -> broadcast::Receiver<StreamPatch> {
        self.patch_tx.subscribe()
    }

    pub fn register_upstream_route(&self, route_key: &str, base_url: &str, client_name: &str) {
        let trimmed = base_url.trim_end_matches('/').to_string();
        self.upstream_routes
            .insert(route_key.to_string(), trimmed.clone());
        let _ = self
            .storage
            .save_upstream_route(route_key, &trimmed, client_name);
    }

    /// Start HTTP/HTTPS proxy server (default `:9090`) and local IPC receiver (default `:9091`).
    pub async fn start(
        self: &Arc<Self>,
        proxy_addr: SocketAddr,
        ipc_addr: SocketAddr,
    ) -> Result<RunningProxy, ProxyError> {
        self.start_with_otlp(proxy_addr, ipc_addr, None).await
    }

    /// Start HTTP/HTTPS proxy (`:9090`), local IPC receiver (`:9091`), and optional OTLP/HTTP JSON receiver (`:4318`).
    pub async fn start_with_otlp(
        self: &Arc<Self>,
        proxy_addr: SocketAddr,
        ipc_addr: SocketAddr,
        otlp_addr: Option<SocketAddr>,
    ) -> Result<RunningProxy, ProxyError> {
        let cancel = CancellationToken::new();

        // Start IPC receiver (`127.0.0.1:9091`)
        let ipc_server = Arc::new(IpcServer::new(
            Arc::clone(&self.storage),
            self.patch_tx.clone(),
        ));
        let bound_ipc = ipc_server
            .bind_and_serve(ipc_addr, cancel.clone())
            .await?;

        // Start optional local OTLP/HTTP JSON receiver (`127.0.0.1:4318`)
        let bound_otlp = if let Some(addr) = otlp_addr {
            let otlp_server = Arc::new(OtlpServer::new(
                Arc::clone(&self.storage),
                self.patch_tx.clone(),
            ));
            match otlp_server.bind_and_serve(addr, cancel.clone()).await {
                Ok(b) => Some(b),
                Err(e) => {
                    tracing::warn!(
                        "Could not bind OTLP receiver on {} ({}); /otlp/v1/traces remains available on proxy port",
                        addr,
                        e
                    );
                    None
                }
            }
        } else {
            None
        };

        // Start HTTP/MITM/Reverse/WebSocket proxy (`127.0.0.1:9090`)
        let listener = TcpListener::bind(proxy_addr).await?;
        let bound_proxy = listener.local_addr()?;
        tracing::info!("Glint proxy listening on http://{}", bound_proxy);

        let engine = Arc::clone(self);
        let loop_cancel = cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = loop_cancel.cancelled() => break,
                    res = listener.accept() => {
                        match res {
                            Ok((stream, _peer)) => {
                                let _ = stream.set_nodelay(true);
                                let eng = Arc::clone(&engine);
                                tokio::spawn(async move {
                                    let io = TokioIo::new(stream);
                                    let service = service_fn(move |req| {
                                        let eng = Arc::clone(&eng);
                                        async move { eng.handle_http_request(req, None).await }
                                    });
                                    let conn = hyper::server::conn::http1::Builder::new()
                                        .preserve_header_case(true)
                                        .title_case_headers(false)
                                        .serve_connection(io, service)
                                        .with_upgrades();
                                    if let Err(e) = conn.await {
                                        tracing::debug!("proxy connection closed: {}", e);
                                    }
                                });
                            }
                            Err(e) => {
                                tracing::warn!("proxy accept error: {}", e);
                            }
                        }
                    }
                }
            }
        });

        Ok(RunningProxy {
            proxy_addr: bound_proxy,
            ipc_addr: bound_ipc,
            otlp_addr: bound_otlp,
            cancel,
        })
    }

    async fn handle_http_request(
        self: Arc<Self>,
        req: Request<Incoming>,
        mitm_origin: Option<String>,
    ) -> Result<Response<BoxBody<Bytes, std::io::Error>>, Infallible> {
        if req.method() == Method::CONNECT {
            return Ok(self.handle_connect(req));
        }

        let path_and_query = req
            .uri()
            .path_and_query()
            .map(|pq| pq.as_str().to_string())
            .unwrap_or_else(|| "/".to_string());
        let path_only = req.uri().path().to_string();

        // Built-in health / CA / OTLP ingestion endpoints on proxy port
        if mitm_origin.is_none() && path_and_query == "/_glint/health" {
            return Ok(json_response(
                StatusCode::OK,
                r#"{"status":"ok","engine":"glint","version":"2.0"}"#,
            ));
        }
        if mitm_origin.is_none() && path_and_query == "/_glint/ca.pem" {
            return Ok(Response::builder()
                .status(StatusCode::OK)
                .header("content-type", "application/x-pem-file")
                .body(full_body(Bytes::from(self.ca.ca_cert_pem().to_string())))
                .unwrap());
        }
        if mitm_origin.is_none()
            && req.method() == Method::POST
            && (path_only == "/otlp/v1/traces" || path_only == "/v1/traces")
        {
            let body_bytes = match req.into_body().collect().await {
                Ok(b) => b.to_bytes(),
                Err(e) => {
                    return Ok(json_response(
                        StatusCode::BAD_REQUEST,
                        &format!(r#"{{"error":"failed reading OTLP body: {e}"}}"#),
                    ));
                }
            };
            return Ok(
                match otlp::ingest_otlp_traces_bytes(&self.storage, &self.patch_tx, &body_bytes) {
                    Ok((turns, mcp)) => json_response(
                        StatusCode::OK,
                        &format!(
                            r#"{{"partialSuccess":{{}},"glintIngested":{{"turns":{turns},"mcpEvents":{mcp}}}}}"#
                        ),
                    ),
                    Err(e) => json_response(
                        StatusCode::BAD_REQUEST,
                        &format!(r#"{{"error":"invalid OTLP payload: {e}"}}"#),
                    ),
                },
            );
        }

        // MCP 2026-07-28 Stateless + Streamable HTTP reverse proxy route: `/mcp-proxy?target=<encoded_url>`
        if mitm_origin.is_none() && path_and_query.starts_with("/mcp-proxy") {
            return Ok(protocols::handle_mcp_reverse_proxy(self, req).await);
        }

        // A2A v1.0 horizontal multi-agent reverse proxy route: `/a2a-proxy?target=<encoded_url>`
        if mitm_origin.is_none() && path_and_query.starts_with("/a2a-proxy") {
            return Ok(protocols::handle_a2a_proxy(self, req, None).await);
        }

        // AG-UI 1.0 & A2UI frontend stream inspector route: `/proxy/ag-ui?target=<encoded_url>`
        if mitm_origin.is_none() && path_and_query.starts_with("/proxy/ag-ui") {
            return Ok(protocols::handle_ag_ui_proxy(self, req).await);
        }

        // Resolve target upstream URL (MITM origin, reverse proxy route, or forward HTTP proxy)
        let (target_url, forced_provider, client_hint) =
            match self.resolve_target_url(&req, mitm_origin.as_deref()) {
                Some(v) => v,
                None => {
                    return Ok(json_response(
                        StatusCode::BAD_REQUEST,
                        r#"{"error":"Missing target upstream URL. Use HTTP proxy mode or /proxy/{anthropic|openai|open-responses|gemini|ollama|ag-ui}/... or /mcp-proxy or /a2a-proxy"}"#,
                    ));
                }
            };

        // Open Responses v2 WebSocket Mode transparent frame Tee proxy
        if protocols::is_websocket_upgrade(&req) {
            return Ok(protocols::handle_websocket_proxy(self, req, target_url, client_hint).await);
        }

        // Auto-detected A2A v1.0 horizontal multi-agent traffic (`A2A-Version` header or `/.well-known/agent-card.json`)
        let target_path = url::Url::parse(&target_url)
            .ok()
            .map(|u| u.path().to_string())
            .unwrap_or_else(|| path_only.clone());
        if protocols::is_a2a_request(&target_path, req.headers()) {
            return Ok(protocols::handle_a2a_proxy(self, req, Some(target_url)).await);
        }

        Ok(self
            .forward_and_inspect_llm(req, target_url, forced_provider, client_hint)
            .await)
    }

    /// Handle HTTP `CONNECT host:port` with SNI Smart Pass-Through (spec §3.1).
    fn handle_connect(
        self: Arc<Self>,
        req: Request<Incoming>,
    ) -> Response<BoxBody<Bytes, std::io::Error>> {
        let authority = req.uri().authority().map(|a| a.as_str().to_string());
        let Some(authority) = authority else {
            return json_response(StatusCode::BAD_REQUEST, r#"{"error":"missing authority"}"#);
        };

        let (host, port) = split_host_port(&authority, 443);
        let engine = Arc::clone(&self);

        tokio::spawn(async move {
            let upgraded = match hyper::upgrade::on(req).await {
                Ok(u) => u,
                Err(e) => {
                    tracing::debug!("CONNECT upgrade failed for {}: {}", authority, e);
                    return;
                }
            };
            let mut client_io = TokioIo::new(upgraded);

            // Peek first TLS ClientHello bytes to inspect SNI (handles IP-based CONNECT too!)
            let mut peek_buf = vec![0u8; 4096];
            let n = match client_io.read(&mut peek_buf).await {
                Ok(0) => return,
                Ok(n) => n,
                Err(_) => return,
            };
            peek_buf.truncate(n);

            let effective_host = parse_client_hello_sni(&peek_buf).unwrap_or_else(|| host.clone());
            let should_mitm = engine.sni.should_intercept(&effective_host, port);

            if !should_mitm {
                // Smart Pass-Through: direct raw TCP tunneling without TLS termination!
                match TcpStream::connect((host.as_str(), port)).await {
                    Ok(mut upstream) => {
                        let _ = upstream.set_nodelay(true);
                        if upstream.write_all(&peek_buf).await.is_ok() {
                            let _ = tokio::io::copy_bidirectional(&mut client_io, &mut upstream).await;
                        }
                    }
                    Err(e) => {
                        tracing::debug!("Pass-through connect failed for {}:{}: {}", host, port, e);
                    }
                }
                return;
            }

            // Allowlisted LLM domain: dynamically sign leaf cert & perform MITM TLS termination
            let server_cfg = match engine.ca.server_config_for_host(&effective_host) {
                Ok(cfg) => cfg,
                Err(e) => {
                    tracing::warn!("Failed generating leaf cert for {}: {}", effective_host, e);
                    return;
                }
            };

            let prefixed_stream = PrefixedIo::new(peek_buf, client_io);
            let acceptor = TlsAcceptor::from(server_cfg);
            let tls_stream = match acceptor.accept(prefixed_stream).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::debug!("MITM TLS handshake failed for {}: {}", effective_host, e);
                    return;
                }
            };

            let origin = if port == 443 {
                format!("https://{effective_host}")
            } else {
                format!("https://{effective_host}:{port}")
            };

            let eng = Arc::clone(&engine);
            let service = service_fn(move |inner_req| {
                let eng = Arc::clone(&eng);
                let orig = origin.clone();
                async move { eng.handle_http_request(inner_req, Some(orig)).await }
            });

            let io = TokioIo::new(tls_stream);
            if let Err(e) = hyper::server::conn::http1::Builder::new()
                .preserve_header_case(true)
                .serve_connection(io, service)
                .with_upgrades()
                .await
            {
                tracing::debug!("MITM inner HTTP connection closed for {}: {}", effective_host, e);
            }
        });

        Response::builder()
            .status(StatusCode::OK)
            .body(full_body(Bytes::new()))
            .unwrap()
    }

    /// Resolve target upstream URL for MITM, reverse proxy (`/proxy/...`), or plain HTTP forward proxy.
    fn resolve_target_url(
        &self,
        req: &Request<Incoming>,
        mitm_origin: Option<&str>,
    ) -> Option<(String, Option<Provider>, Option<String>)> {
        let uri = req.uri();
        let raw_pq = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
        let (pq_after_query, query_target, query_agent) = strip_glint_query_params(raw_pq);

        if let Some(origin) = mitm_origin {
            let full = format!("{origin}{pq_after_query}");
            return Some((full, None, query_agent));
        }

        // Optional single-env-var agent naming prefix:
        // `/proxy/agent/{agent_name}/{openai|anthropic|open-responses|gemini|ollama|upstream/...}`
        let (pq, path_agent) = if let Some(after_agent) = pq_after_query.strip_prefix("/proxy/agent/")
        {
            if let Some((agent_seg, rest)) = after_agent.split_once('/') {
                let decoded_agent = urlencoding::decode(agent_seg)
                    .map(|c| c.into_owned())
                    .unwrap_or_else(|_| agent_seg.to_string());
                let rewritten = format!("/proxy/{rest}");
                (rewritten, Some(decoded_agent))
            } else {
                (pq_after_query, None)
            }
        } else {
            (pq_after_query, None)
        };

        let resolved_agent_hint = query_agent.or(path_agent);
        let dynamic_target = extract_glint_target_header(req.headers()).or(query_target);

        // Universal SDK-safe certificate-free upstream proxy:
        // `/proxy/upstream/{http|https}/{host[:port]}/{path...}`
        // Works seamlessly with OpenAI/Anthropic SDKs appending `/chat/completions`, `/responses`, `/messages`
        // for DeepSeek, OpenRouter, vLLM, SiliconFlow, Groq, Together, corporate gateways, etc.
        if let Some(rest) = pq.strip_prefix("/proxy/upstream/") {
            if let Some((scheme, after_scheme)) = rest.split_once('/') {
                let scheme_lower = scheme.to_ascii_lowercase();
                if scheme_lower == "http" || scheme_lower == "https" {
                    let (host, tail) = match after_scheme.split_once('/') {
                        Some((h, t)) => (h, format!("/{t}")),
                        None => match after_scheme.split_once('?') {
                            Some((h, q)) => (h, format!("/?{q}")),
                            None => (after_scheme, "/".to_string()),
                        },
                    };
                    if !host.is_empty() {
                        let target_url = format!("{scheme_lower}://{host}{tail}");
                        return Some((target_url, None, resolved_agent_hint));
                    }
                }
            }
        }

        // Certificate-free reverse proxy routes (spec §3.1 + Open Responses v2 + dynamic target override)
        if let Some(rest) = pq.strip_prefix("/proxy/anthropic") {
            let base = dynamic_target
                .or_else(|| self.upstream_routes.get("anthropic").map(|v| v.value().clone()))
                .unwrap_or_else(|| "https://api.anthropic.com".to_string());
            return Some((
                join_base_and_rest(&base, rest, "/"),
                Some(Provider::Anthropic),
                resolved_agent_hint,
            ));
        }
        if let Some(rest) = pq.strip_prefix("/proxy/open-responses") {
            let base = dynamic_target
                .or_else(|| {
                    self.upstream_routes
                        .get("open-responses")
                        .or_else(|| self.upstream_routes.get("openai"))
                        .map(|v| v.value().clone())
                })
                .unwrap_or_else(|| "https://api.openai.com".to_string());
            return Some((
                join_base_and_rest(&base, rest, "/v1/responses"),
                Some(Provider::OpenAI),
                resolved_agent_hint.or_else(|| Some("open-responses".to_string())),
            ));
        }
        if let Some(rest) = pq.strip_prefix("/proxy/openai") {
            let base = dynamic_target
                .or_else(|| self.upstream_routes.get("openai").map(|v| v.value().clone()))
                .unwrap_or_else(|| "https://api.openai.com".to_string());
            return Some((
                join_base_and_rest(&base, rest, "/"),
                Some(Provider::OpenAI),
                resolved_agent_hint,
            ));
        }
        if let Some(rest) = pq.strip_prefix("/proxy/gemini") {
            let base = dynamic_target
                .or_else(|| self.upstream_routes.get("gemini").map(|v| v.value().clone()))
                .unwrap_or_else(|| "https://generativelanguage.googleapis.com".to_string());
            return Some((
                join_base_and_rest(&base, rest, "/"),
                Some(Provider::Gemini),
                resolved_agent_hint,
            ));
        }
        if let Some(rest) = pq.strip_prefix("/proxy/ollama") {
            let base = dynamic_target
                .or_else(|| self.upstream_routes.get("ollama").map(|v| v.value().clone()))
                .unwrap_or_else(|| "http://127.0.0.1:11434".to_string());
            return Some((
                join_base_and_rest(&base, rest, "/"),
                Some(Provider::Ollama),
                resolved_agent_hint,
            ));
        }
        if let Some(rest) = pq.strip_prefix("/proxy/custom/") {
            if let Some((route_key, suffix)) = rest.split_once('/') {
                if let Some(base) = self.upstream_routes.get(route_key) {
                    let provider_hint = if route_key.contains("anthropic") {
                        Some(Provider::Anthropic)
                    } else if route_key.contains("gemini") {
                        Some(Provider::Gemini)
                    } else if route_key.contains("ollama") {
                        Some(Provider::Ollama)
                    } else {
                        Some(Provider::OpenAI)
                    };
                    return Some((
                        format!("{}/{}", base.value().trim_end_matches('/'), suffix),
                        provider_hint,
                        resolved_agent_hint,
                    ));
                }
            }
        }

        // Standard HTTP forward proxy (absolute URI like `http://127.0.0.1:11434/api/chat`)
        if uri.scheme().is_some() && uri.authority().is_some() {
            return Some((uri.to_string(), None, resolved_agent_hint));
        }

        None
    }

    /// Forward an LLM HTTP request with zero-latency SSE Tee Stream capture (spec §3.1).
    async fn forward_and_inspect_llm(
        self: Arc<Self>,
        req: Request<Incoming>,
        target_url: String,
        forced_provider: Option<Provider>,
        client_hint: Option<String>,
    ) -> Response<BoxBody<Bytes, std::io::Error>> {
        let started_at = Instant::now();
        let created_at_ms = chrono::Utc::now().timestamp_millis();
        let method = req.method().clone();
        let orig_headers = req.headers().clone();

        let client_name = extract_glint_agent_header(&orig_headers)
            .or(client_hint)
            .unwrap_or_else(|| infer_client_from_headers(&orig_headers));
        let workspace_path = extract_glint_workspace_header(&orig_headers);

        // Read incoming request body (LLM JSON prompts are bounded and must be forwarded as body)
        let req_bytes = match req.into_body().collect().await {
            Ok(b) => b.to_bytes(),
            Err(e) => {
                return json_response(
                    StatusCode::BAD_GATEWAY,
                    &format!(r#"{{"error":"failed reading request body: {e}"}}"#),
                );
            }
        };

        let parsed_url = url::Url::parse(&target_url).ok();
        let host = parsed_url
            .as_ref()
            .and_then(|u| u.host_str())
            .unwrap_or("");
        let path = parsed_url
            .as_ref()
            .map(|u| u.path())
            .unwrap_or("/");

        let provider = forced_provider.or_else(|| detect_provider(host, path));
        let parsed_req = if method == Method::POST {
            provider.and_then(|p| parse_request(p, path, &req_bytes).ok())
        } else {
            None
        };

        // Pre-resolve Merkle prefix & emit TurnStarted immediately for live UI streaming!
        let active_capture = if let Some(parsed) = parsed_req {
            let resolution = self.tree.resolve_prefix(
                &client_name,
                &parsed.system_blocks,
                &parsed.input_messages,
                created_at_ms,
            );
            let turn_id = uuid::Uuid::new_v4().to_string();
            let raw_req_hash = self.storage.put_blob(&req_bytes).ok();

            let preview = parsed
                .input_messages
                .iter()
                .rev()
                .find(|m| m.role == glint_protocol::Role::User)
                .map(|m| glint_protocol::truncate_utf8_preview(m.combined_text().trim(), 96))
                .unwrap_or_else(|| parsed.model.clone());

            let start_summary = TurnSummary {
                id: turn_id.clone(),
                session_id: resolution.session_id.clone(),
                parent_turn_id: resolution.parent_turn_id.clone(),
                is_replay: false,
                context_compacted: resolution.context_compacted || parsed.is_compaction,
                provider: parsed.provider,
                model: parsed.model.clone(),
                ttft_ms: 0,
                total_ms: 0,
                tps: 0.0,
                tools_schema_tokens: parsed.tools_schema_tokens,
                system_tokens: parsed.system_tokens,
                usage: UnifiedUsage::default(),
                cost_usd: 0.0,
                status_code: 0,
                has_error: false,
                created_at_ms,
                preview,
                token_spike: false,
                culprit_message_index: None,
                is_streaming: true,
                security_alert_count: 0,
            };
            let start_session = SessionSummary {
                id: resolution.session_id.clone(),
                client_name: client_name.clone(),
                workspace_path: workspace_path.clone(),
                started_at_ms: created_at_ms,
                updated_at_ms: created_at_ms,
                total_cost_usd: 0.0,
                turn_count: 1,
                mcp_event_count: 0,
            };
            let _ = self.storage.upsert_session(&start_session);
            let _ = self.patch_tx.send(StreamPatch::TurnStarted {
                summary: start_summary,
                session: start_session,
            });

            Some((turn_id, parsed, resolution, raw_req_hash))
        } else {
            None
        };

        // Build upstream reqwest request, stripping hop-by-hop and internal `x-glint-*` headers
        let mut upstream_req = self.http_client.request(method.clone(), &target_url);
        let mut req_headers_map = BTreeMap::new();
        for (name, val) in orig_headers.iter() {
            let n = name.as_str().to_ascii_lowercase();
            if let Ok(v) = val.to_str() {
                req_headers_map.insert(name.as_str().to_string(), v.to_string());
            }
            if n.starts_with("x-glint-")
                || matches!(
                    n.as_str(),
                    "host"
                        | "connection"
                        | "proxy-connection"
                        | "keep-alive"
                        | "transfer-encoding"
                        | "content-length"
                        | "accept-encoding"
                )
            {
                continue;
            }
            upstream_req = upstream_req.header(name.as_str(), val.as_bytes());
        }
        // Request identity encoding on intercepted LLM calls so SSE & JSON tee capture is readable without latency
        if active_capture.is_some() {
            upstream_req = upstream_req.header("accept-encoding", "identity");
        } else if let Some(ae) = orig_headers.get("accept-encoding") {
            upstream_req = upstream_req.header("accept-encoding", ae.as_bytes());
        }

        if !req_bytes.is_empty() {
            upstream_req = upstream_req.body(req_bytes.clone());
        }

        let upstream_resp = match upstream_req.send().await {
            Ok(r) => r,
            Err(e) => {
                return json_response(
                    StatusCode::BAD_GATEWAY,
                    &format!(r#"{{"error":"upstream request failed: {e}"}}"#),
                );
            }
        };

        let status = upstream_resp.status();
        let resp_headers = upstream_resp.headers().clone();
        let is_sse_or_ndjson = resp_headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(|ct| {
                let l = ct.to_ascii_lowercase();
                l.contains("text/event-stream") || l.contains("application/x-ndjson")
            })
            .unwrap_or(false)
            || active_capture
                .as_ref()
                .map(|(_, p, _, _)| p.is_streaming)
                .unwrap_or(false);

        let mut resp_headers_map = BTreeMap::new();
        let mut resp_builder = Response::builder().status(status);
        for (name, val) in resp_headers.iter() {
            let n = name.as_str().to_ascii_lowercase();
            if let Ok(v) = val.to_str() {
                resp_headers_map.insert(name.as_str().to_string(), v.to_string());
            }
            if matches!(
                n.as_str(),
                "connection" | "keep-alive" | "transfer-encoding" | "content-length"
            ) {
                continue;
            }
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(name.as_str().as_bytes()),
                HeaderValue::from_bytes(val.as_bytes()),
            ) {
                resp_builder = resp_builder.header(hn, hv);
            }
        }

        // Zero-Latency SSE / Streaming Tee (spec §3.1):
        // Downstream receives each chunk immediately with zero buffering; a cloned Bytes stream
        // feeds the async parser task through tokio::sync::mpsc!
        let (down_tx, down_rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(64);
        let (tee_tx, mut tee_rx) = mpsc::channel::<Bytes>(256);

        let mut byte_stream = upstream_resp.bytes_stream();
        tokio::spawn(async move {
            while let Some(item) = byte_stream.next().await {
                match item {
                    Ok(chunk) => {
                        let _ = tee_tx.try_send(chunk.clone());
                        if down_tx.send(Ok(Frame::data(chunk))).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = down_tx.send(Err(std::io::Error::other(e))).await;
                        break;
                    }
                }
            }
        });

        // Background async capture & SSE parsing task
        if let Some((turn_id, parsed, resolution, raw_req_hash)) = active_capture {
            let engine = Arc::clone(&self);
            let url_owned = target_url.clone();
            let path_owned = path.to_string();
            let method_str = method.as_str().to_string();
            let status_u16 = status.as_u16();
            let client_owned = client_name.clone();
            let workspace_owned = workspace_path.clone();

            tokio::spawn(async move {
                let mut raw_response_buf = Vec::new();
                let mut ttft_ms: Option<u64> = None;

                let finished = if is_sse_or_ndjson && status_u16 < 400 {
                    let mut parser = create_stream_parser(
                        parsed.provider,
                        &path_owned,
                        parsed.turn_index_hint,
                    );
                    while let Some(chunk) = tee_rx.recv().await {
                        if raw_response_buf.len() < 4 * 1024 * 1024 {
                            raw_response_buf.extend_from_slice(&chunk);
                        }
                        let deltas = parser.feed(&chunk);
                        for d in deltas {
                            if d.has_content && ttft_ms.is_none() {
                                ttft_ms = Some(started_at.elapsed().as_millis() as u64);
                            }
                            if !d.text_delta.is_empty()
                                || !d.thinking_delta.is_empty()
                                || d.tool_call_name.is_some()
                            {
                                let _ = engine.patch_tx.send(StreamPatch::TurnDelta {
                                    turn_id: turn_id.clone(),
                                    session_id: resolution.session_id.clone(),
                                    text_delta: d.text_delta,
                                    thinking_delta: d.thinking_delta,
                                    tool_call_name: d.tool_call_name,
                                    ttft_ms,
                                });
                            }
                        }
                    }
                    parser.finish()
                } else {
                    while let Some(chunk) = tee_rx.recv().await {
                        if raw_response_buf.len() < 4 * 1024 * 1024 {
                            raw_response_buf.extend_from_slice(&chunk);
                        }
                    }
                    ttft_ms = Some(started_at.elapsed().as_millis() as u64);
                    parse_non_streaming_response(
                        parsed.provider,
                        &path_owned,
                        &raw_response_buf,
                        parsed.turn_index_hint,
                    )
                    .unwrap_or_else(|e| glint_adapters::StreamFinished {
                        model: Some(parsed.model.clone()),
                        output_message: glint_protocol::UnifiedMessage::new(
                            glint_protocol::Role::Assistant,
                            vec![],
                        ),
                        usage: UnifiedUsage::default(),
                        sse_event_count: 0,
                        sse_events_preview: vec![],
                        error_message: Some(if status_u16 >= 400 {
                            String::from_utf8_lossy(&raw_response_buf).into_owned()
                        } else {
                            e.to_string()
                        }),
                        assistant_phase: None,
                        item_statuses: Vec::new(),
                        compaction_before_tokens: None,
                    })
                };

                let total_ms = started_at.elapsed().as_millis() as u64;
                let final_ttft = ttft_ms.unwrap_or(total_ms);
                let sse_event_count = finished.sse_event_count;
                let sse_preview = if finished.sse_events_preview.is_empty() {
                    None
                } else {
                    Some(finished.sse_events_preview.clone())
                };

                let mut turn = build_unified_turn(&parsed, finished, final_ttft, total_ms, status_u16);
                turn.id = turn_id.clone();
                turn.session_id = resolution.session_id.clone();
                turn.parent_turn_id = resolution.parent_turn_id.clone();
                turn.context_compacted = resolution.context_compacted || parsed.is_compaction;
                turn.client_name = client_owned.clone();
                turn.workspace_path = workspace_owned;
                turn.created_at_ms = created_at_ms;
                turn.prefix_hash = Some(resolution.prefix_hash_hex.clone());
                turn.raw_request_blob_hash = raw_req_hash;
                turn.raw_response_blob_hash = engine.storage.put_blob(&raw_response_buf).ok();
                turn.http_meta = Some(HttpMetadata {
                    method: method_str,
                    url: url_owned,
                    status_code: status_u16,
                    request_headers: req_headers_map,
                    response_headers: resp_headers_map,
                    is_streaming: is_sse_or_ndjson,
                    sse_event_count,
                    sse_events_preview: sse_preview,
                });

                let now_ms = chrono::Utc::now().timestamp_millis();
                if !turn.has_error {
                    let end_hash = engine.tree.record_completion(
                        &resolution,
                        &client_owned,
                        &turn.id,
                        &turn.output_message,
                        now_ms,
                    );
                    turn.end_hash = Some(end_hash);
                }

                match engine.storage.save_turn(&turn) {
                    Ok((summary, session)) => {
                        let _ = engine
                            .patch_tx
                            .send(StreamPatch::TurnMetaUpdated { summary, session });
                    }
                    Err(e) => {
                        tracing::warn!("Failed persisting turn {}: {}", turn.id, e);
                    }
                }
            });
        } else {
            // Drain tee_rx so sender never stalls
            tokio::spawn(async move {
                while tee_rx.recv().await.is_some() {}
            });
        }

        let body = BoxBody::new(StreamBody::new(ReceiverStream::new(down_rx)));
        resp_builder.body(body).unwrap_or_else(|_| {
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                r#"{"error":"failed building response"}"#,
            )
        })
    }
}

pub(crate) fn extract_glint_agent_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-glint-agent")
        .or_else(|| headers.get("x-glint-client"))
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(crate) fn extract_glint_workspace_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-glint-workspace")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn extract_glint_target_header(headers: &HeaderMap) -> Option<String> {
    let raw = headers
        .get("x-glint-target")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())?;
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        Some(raw.trim_end_matches('/').to_string())
    } else {
        None
    }
}

/// Extract optional Glint control query params (`target`, `agent`) and strip them from the forwarded path/query.
/// Also handles naive SDK path concatenation where an SDK appends `/v1/chat/completions` onto a `?target=...` base URL.
fn strip_glint_query_params(raw_pq: &str) -> (String, Option<String>, Option<String>) {
    let Some((path_part, query_part)) = raw_pq.split_once('?') else {
        return (raw_pq.to_string(), None, None);
    };

    let mut path_buf = path_part.to_string();
    let mut kept_params: Vec<&str> = Vec::new();
    let mut target_val: Option<String> = None;
    let mut agent_val: Option<String> = None;

    for pair in query_part.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        match k {
            "target" => {
                // Handle naive SDK append like `target=https%3A%2F%2Fapi.deepseek.com/v1/chat/completions`
                let (encoded_target, appended_path) = match v.find('/') {
                    Some(idx) => (&v[..idx], Some(&v[idx..])),
                    None => (v, None),
                };
                if let Ok(decoded) = urlencoding::decode(encoded_target) {
                    let s = decoded.trim();
                    let lower = s.to_ascii_lowercase();
                    if lower.starts_with("http://") || lower.starts_with("https://") {
                        target_val = Some(s.trim_end_matches('/').to_string());
                    }
                }
                if let Some(extra) = appended_path {
                    if !extra.is_empty() {
                        path_buf.push_str(extra);
                    }
                }
            }
            "agent" => {
                if let Ok(decoded) = urlencoding::decode(v) {
                    let s = decoded.trim();
                    if !s.is_empty() {
                        agent_val = Some(s.to_string());
                    }
                }
            }
            _ => kept_params.push(pair),
        }
    }

    let clean_pq = if kept_params.is_empty() {
        path_buf
    } else {
        format!("{path_buf}?{}", kept_params.join("&"))
    };
    (clean_pq, target_val, agent_val)
}

fn join_base_and_rest(base: &str, rest: &str, default_suffix: &str) -> String {
    let base_trimmed = base.trim_end_matches('/');
    if rest.is_empty() {
        format!("{base_trimmed}{default_suffix}")
    } else if rest.starts_with('/') || rest.starts_with('?') {
        format!("{base_trimmed}{rest}")
    } else {
        format!("{base_trimmed}/{rest}")
    }
}

pub(crate) fn infer_client_from_headers(headers: &HeaderMap) -> String {
    let ua = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ua.contains("claude-cli") || ua.contains("claude-code") {
        "claude-code".to_string()
    } else if ua.contains("antigravity") || ua.contains("gemini-cli") {
        "antigravity".to_string()
    } else if ua.contains("codex") {
        "codex".to_string()
    } else if ua.contains("cursor") {
        "cursor".to_string()
    } else if ua.contains("goose") {
        "goose".to_string()
    } else if ua.contains("anthropic") {
        "anthropic-sdk".to_string()
    } else if ua.contains("openai") {
        "openai-sdk".to_string()
    } else if ua.contains("python") || ua.contains("httpx") {
        "python-agent".to_string()
    } else if ua.contains("node") || ua.contains("undici") {
        "node-agent".to_string()
    } else {
        "local-client".to_string()
    }
}

fn split_host_port(authority: &str, default_port: u16) -> (String, u16) {
    if let Ok(uri) = authority.parse::<Uri>() {
        if let Some(h) = uri.host() {
            return (h.to_string(), uri.port_u16().unwrap_or(default_port));
        }
    }
    if let Some((h, p)) = authority.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return (h.trim_matches(['[', ']']).to_string(), port);
        }
    }
    (authority.to_string(), default_port)
}

pub(crate) fn full_body(b: Bytes) -> BoxBody<Bytes, std::io::Error> {
    BoxBody::new(Full::new(b).map_err(|never| match never {}))
}

pub(crate) fn json_response(
    status: StatusCode,
    body: &str,
) -> Response<BoxBody<Bytes, std::io::Error>> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(full_body(Bytes::from(body.to_string())))
        .unwrap()
}

/// AsyncRead + AsyncWrite wrapper that replays peeked TLS ClientHello bytes before reading inner stream.
struct PrefixedIo<T> {
    prefix: Vec<u8>,
    pos: usize,
    inner: T,
}

impl<T> PrefixedIo<T> {
    fn new(prefix: Vec<u8>, inner: T) -> Self {
        Self {
            prefix,
            pos: 0,
            inner,
        }
    }
}

impl<T: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for PrefixedIo<T> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if self.pos < self.prefix.len() {
            let remaining = &self.prefix[self.pos..];
            let to_copy = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..to_copy]);
            self.pos += to_copy;
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for PrefixedIo<T> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}
