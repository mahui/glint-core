//! Embedding `glint-core` in your own Rust binary or test harness.
//!
//! Demonstrates:
//!   1. Opening a local `GlintStorage` (SQLite WAL + Zstd deduplicated blobs)
//!   2. Starting `ProxyEngine` with IPC + OTLP/HTTP JSON receivers on ephemeral ports
//!   3. Subscribing to live `StreamPatch` events (`TurnMetaUpdated`, `McpEventAdded`)
//!   4. Ingesting an OTel GenAI + MCP trace batch over HTTP (`POST /otlp/v1/traces`)
//!   5. Running OWASP Agentic Top 10 security linting (`lint_turn_security`),
//!      redacted Markdown export (`export_turn_markdown`), and OTLP export (`export_session_otlp_json`)
//!
//! Run a complete self-contained round-trip (exits 0 in ~1s):
//!   cargo run -p glint-proxy --example embedded_inspector -- --self-test
//!
//! Or keep the embedded proxy running on ephemeral ports until Ctrl+C:
//!   cargo run -p glint-proxy --example embedded_inspector

use glint_protocol::{
    export_session_otlp_json, export_turn_markdown, lint_turn_security, StreamPatch,
};
use glint_proxy::ProxyEngine;
use glint_storage::GlintStorage;
use glint_tree::TreeIndex;
use serde_json::json;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let self_test = std::env::args().any(|a| a == "--self-test");

    // 1. Create an isolated workspace directory for this embedded instance
    let tmp_dir = std::env::temp_dir().join(format!("glint-embedded-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir)?;
    let db_path = tmp_dir.join("glint.db");

    // 2. Initialize GlintStorage (SQLite WAL + Zstd blobs), Merkle TreeIndex, and ProxyEngine
    let storage = Arc::new(GlintStorage::open(&db_path)?);
    let tree = Arc::new(TreeIndex::new());
    let engine = ProxyEngine::new(tmp_dir.clone(), Arc::clone(&storage), tree)?;

    // 3. Subscribe to live StreamPatch events before starting the server
    let mut patch_rx = engine.subscribe();

    // Bind to ephemeral localhost ports (`:0`) so this example never collides with a running daemon
    let ephem = SocketAddr::from(([127, 0, 0, 1], 0));
    let running = engine
        .start_with_otlp(ephem, ephem, Some(ephem))
        .await?;

    println!("Embedded Glint engine started:");
    println!("  Proxy: http://{}", running.proxy_addr);
    println!("  IPC:   tcp://{}", running.ipc_addr);
    if let Some(otlp) = running.otlp_addr {
        println!("  OTLP:  http://{otlp}/v1/traces");
    }

    if !self_test {
        println!("Press Ctrl+C to stop...");
        tokio::spawn(async move {
            while let Ok(patch) = patch_rx.recv().await {
                match patch {
                    StreamPatch::TurnMetaUpdated { summary, .. } => {
                        println!(
                            "[TURN] {} {} in={} out={} cost=${:.5} alerts={}",
                            summary.provider.display_name(),
                            summary.model,
                            summary.usage.input_tokens,
                            summary.usage.output_tokens,
                            summary.cost_usd,
                            summary.security_alert_count
                        );
                    }
                    StreamPatch::McpEventAdded { event } => {
                        println!(
                            "[MCP]  {} {} ({}B)",
                            event.server_name, event.method, event.payload_bytes
                        );
                    }
                    _ => {}
                }
            }
        });
        tokio::signal::ctrl_c().await?;
        running.shutdown();
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return Ok(());
    }

    // 4. Self-test mode: verify /_glint/health and POST an OTel GenAI + MCP trace batch
    let client = reqwest::Client::new();
    let health: serde_json::Value = client
        .get(format!("http://{}/_glint/health", running.proxy_addr))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(health["status"], "ok");
    println!("[PASS] /_glint/health -> {health}");

    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)?
        .as_nanos();
    let session_id = "embedded-demo-session";
    let otlp_payload = json!({
        "resourceSpans": [{
            "resource": {
                "attributes": [
                    { "key": "service.name", "value": { "stringValue": "rust-embedded-agent" } }
                ]
            },
            "scopeSpans": [{
                "spans": [
                    {
                        "traceId": "0123456789abcdef0123456789abcdef",
                        "spanId": "1111111111111111",
                        "name": "chat gpt-4.1-mini",
                        "kind": 3,
                        "startTimeUnixNano": (now_ns - 800_000_000).to_string(),
                        "endTimeUnixNano": now_ns.to_string(),
                        "attributes": [
                            { "key": "gen_ai.operation.name", "value": { "stringValue": "chat" } },
                            { "key": "gen_ai.system", "value": { "stringValue": "openai" } },
                            { "key": "gen_ai.request.model", "value": { "stringValue": "gpt-4.1-mini" } },
                            { "key": "gen_ai.conversation.id", "value": { "stringValue": session_id } },
                            { "key": "gen_ai.usage.input_tokens", "value": { "intValue": "1200" } },
                            { "key": "gen_ai.usage.output_tokens", "value": { "intValue": "180" } },
                            { "key": "input.value", "value": { "stringValue": "Analyze cache hit rate (redaction test key: sk-proj-1234567890abcdefghijklmno)" } },
                            { "key": "output.value", "value": { "stringValue": "Prompt prefix caching is healthy at 84%." } }
                        ],
                        "status": { "code": 1 }
                    },
                    {
                        "traceId": "0123456789abcdef0123456789abcdef",
                        "spanId": "2222222222222222",
                        "parentSpanId": "1111111111111111",
                        "name": "mcp read_metrics",
                        "kind": 3,
                        "startTimeUnixNano": (now_ns - 500_000_000).to_string(),
                        "endTimeUnixNano": (now_ns - 350_000_000).to_string(),
                        "attributes": [
                            { "key": "gen_ai.operation.name", "value": { "stringValue": "execute_tool" } },
                            { "key": "gen_ai.conversation.id", "value": { "stringValue": session_id } },
                            { "key": "mcp.method.name", "value": { "stringValue": "tools/call" } },
                            { "key": "mcp.server.name", "value": { "stringValue": "metrics-mcp" } },
                            { "key": "gen_ai.tool.name", "value": { "stringValue": "read_metrics" } },
                            { "key": "output.value", "value": { "stringValue": "{\"cache_hit_ratio\":0.84}" } }
                        ],
                        "status": { "code": 1 }
                    }
                ]
            }]
        }]
    });

    let otlp_endpoint = format!(
        "http://{}/v1/traces",
        running.otlp_addr.unwrap_or(running.proxy_addr)
    );
    let ingest_resp: serde_json::Value = client
        .post(&otlp_endpoint)
        .json(&otlp_payload)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(ingest_resp["glintIngested"]["turns"], 1);
    assert_eq!(ingest_resp["glintIngested"]["mcpEvents"], 1);
    println!("[PASS] OTLP ingest -> {ingest_resp}");

    // Confirm both live StreamPatch events arrived
    let mut saw_turn = false;
    let mut saw_mcp = false;
    for _ in 0..2 {
        let patch = tokio::time::timeout(Duration::from_secs(2), patch_rx.recv()).await??;
        match patch {
            StreamPatch::TurnMetaUpdated { summary, .. } => {
                saw_turn = true;
                println!(
                    "[PASS] Live StreamPatch::TurnMetaUpdated -> model={} alerts={}",
                    summary.model, summary.security_alert_count
                );
            }
            StreamPatch::McpEventAdded { event } => {
                saw_mcp = true;
                println!(
                    "[PASS] Live StreamPatch::McpEventAdded -> server={} tool={:?}",
                    event.server_name, event.tool_name
                );
            }
            _ => {}
        }
    }
    assert!(saw_turn && saw_mcp, "expected both turn and MCP live patches");

    // 5. Read back persisted turn, run OWASP Agentic linter, export redacted Markdown & OTLP JSON
    let turn = storage
        .get_turn("otel-1111111111111111", false)?
        .expect("ingested turn must exist in SQLite");
    let findings = lint_turn_security(&turn);
    assert!(
        findings.iter().any(|f| f.owasp_code == "ASI03"),
        "expected OWASP ASI03 secret-leak finding for embedded API key"
    );
    println!(
        "[PASS] OWASP Agentic lint detected {} finding(s): [{}] {}",
        findings.len(),
        findings[0].owasp_code,
        findings[0].title
    );

    let redacted_md = export_turn_markdown(&turn, true);
    assert!(
        !redacted_md.contains("sk-proj-1234567890abcdefghijklmno"),
        "redacted Markdown must mask leaked OpenAI API key"
    );
    println!(
        "[PASS] Redacted Markdown export ({} bytes, secret masked)",
        redacted_md.len()
    );

    let mcp_events = storage.list_session_mcp_events(session_id)?;
    let exported_otlp = export_session_otlp_json(session_id, &[turn], &mcp_events, false);
    assert!(exported_otlp["resourceSpans"].is_array());
    println!("[PASS] Bidirectional OTLP export generated valid ExportTraceServiceRequest");

    // 6. Shut down gracefully and remove temp workspace
    running.shutdown();
    let _ = std::fs::remove_dir_all(&tmp_dir);
    println!("\nAll embedded_inspector self-test checks passed!");
    Ok(())
}
