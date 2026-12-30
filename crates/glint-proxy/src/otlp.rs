use bytes::Bytes;
use glint_protocol::{lint_turn_security, parse_otlp_traces_json, StreamPatch};
use glint_storage::GlintStorage;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{combinators::BoxBody, BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// Standard OpenTelemetry OTLP/HTTP JSON receiver port (`127.0.0.1:4318`).
pub const DEFAULT_OTLP_PORT: u16 = 4318;

/// Ingest an OTLP/HTTP JSON `ExportTraceServiceRequest` payload (`gen_ai.*`, `mcp.*`, OpenInference `llm.*`).
pub fn ingest_otlp_traces_bytes(
    storage: &Arc<GlintStorage>,
    patch_tx: &broadcast::Sender<StreamPatch>,
    body: &[u8],
) -> Result<(usize, usize), String> {
    let val: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| format!("invalid JSON: {e}"))?;
    let batch = parse_otlp_traces_json(&val);
    let mut saved_turns = 0usize;
    let mut saved_mcp = 0usize;

    for mut turn in batch.turns {
        turn.security_findings = lint_turn_security(&turn);
        match storage.save_turn(&turn) {
            Ok((summary, session)) => {
                saved_turns += 1;
                let _ = patch_tx.send(StreamPatch::TurnMetaUpdated { summary, session });
            }
            Err(e) => {
                tracing::warn!("Failed saving OTLP turn {}: {}", turn.id, e);
            }
        }
    }

    for mut ev in batch.mcp_events {
        let preview = ev.preview.clone();
        match storage.save_mcp_event(&mut ev, preview.as_deref()) {
            Ok(()) => {
                saved_mcp += 1;
                let _ = patch_tx.send(StreamPatch::McpEventAdded { event: ev });
            }
            Err(e) => {
                tracing::warn!("Failed saving OTLP MCP event {}: {}", ev.id, e);
            }
        }
    }

    Ok((saved_turns, saved_mcp))
}

/// Local OTLP/HTTP JSON server listening on `127.0.0.1:4318` (`POST /v1/traces`).
pub struct OtlpServer {
    storage: Arc<GlintStorage>,
    patch_tx: broadcast::Sender<StreamPatch>,
}

impl OtlpServer {
    pub fn new(storage: Arc<GlintStorage>, patch_tx: broadcast::Sender<StreamPatch>) -> Self {
        Self { storage, patch_tx }
    }

    pub async fn bind_and_serve(
        self: Arc<Self>,
        addr: SocketAddr,
        cancel: CancellationToken,
    ) -> std::io::Result<SocketAddr> {
        let listener = TcpListener::bind(addr).await?;
        let bound = listener.local_addr()?;
        tracing::info!("Glint OTLP/HTTP JSON receiver listening on http://{}", bound);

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
                                    let io = TokioIo::new(stream);
                                    let service = service_fn(move |req| {
                                        let srv = Arc::clone(&srv);
                                        async move { srv.handle_request(req).await }
                                    });
                                    let conn = hyper::server::conn::http1::Builder::new()
                                        .serve_connection(io, service);
                                    if let Err(e) = conn.await {
                                        tracing::debug!("OTLP connection closed: {}", e);
                                    }
                                });
                            }
                            Err(e) => {
                                tracing::warn!("OTLP accept error: {}", e);
                            }
                        }
                    }
                }
            }
        });

        Ok(bound)
    }

    async fn handle_request(
        self: Arc<Self>,
        req: Request<Incoming>,
    ) -> Result<Response<BoxBody<Bytes, std::io::Error>>, Infallible> {
        let path = req.uri().path().to_string();
        let method = req.method().clone();

        if method == Method::GET && (path == "/health" || path == "/_glint/health") {
            return Ok(otlp_json_resp(
                StatusCode::OK,
                r#"{"status":"ok","receiver":"glint-otlp-http-json"}"#,
            ));
        }

        if method == Method::POST && (path == "/v1/traces" || path == "/otlp/v1/traces") {
            let body_bytes = match req.into_body().collect().await {
                Ok(b) => b.to_bytes(),
                Err(e) => {
                    return Ok(otlp_json_resp(
                        StatusCode::BAD_REQUEST,
                        &format!(r#"{{"error":"failed reading OTLP body: {e}"}}"#),
                    ));
                }
            };
            return Ok(match ingest_otlp_traces_bytes(&self.storage, &self.patch_tx, &body_bytes) {
                Ok((turns, mcp)) => otlp_json_resp(
                    StatusCode::OK,
                    &format!(
                        r#"{{"partialSuccess":{{}},"glintIngested":{{"turns":{turns},"mcpEvents":{mcp}}}}}"#
                    ),
                ),
                Err(e) => otlp_json_resp(
                    StatusCode::BAD_REQUEST,
                    &format!(r#"{{"error":"invalid OTLP/HTTP JSON payload: {e}"}}"#),
                ),
            });
        }

        // Accept metrics/logs gracefully with 200 OK empty response so OTel SDKs don't log noisy retries
        if method == Method::POST && (path == "/v1/metrics" || path == "/v1/logs") {
            let _ = req.into_body().collect().await;
            return Ok(otlp_json_resp(StatusCode::OK, r#"{}"#));
        }

        Ok(otlp_json_resp(
            StatusCode::NOT_FOUND,
            r#"{"error":"use POST /v1/traces with OTLP/HTTP JSON"}"#,
        ))
    }
}

fn otlp_json_resp(status: StatusCode, body: &str) -> Response<BoxBody<Bytes, std::io::Error>> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(BoxBody::new(
            Full::new(Bytes::from(body.to_string())).map_err(|never| match never {}),
        ))
        .unwrap()
}
