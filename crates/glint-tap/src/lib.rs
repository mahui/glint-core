use glint_protocol::{
    sha256_hex, IpcEnvelope, TapDirection, TapPacket, TapProtocol, TAP_OFFLOAD_THRESHOLD_BYTES,
};
use owo_colors::OwoColorize;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::Command;
use tokio::sync::mpsc;

/// Bounded IPC channel capacity (spec §3.4: 256 frames, `try_send` drops on full).
pub const IPC_CHANNEL_CAPACITY: usize = 256;
/// Fail-open connect timeout: 20ms (spec §3.4).
pub const IPC_CONNECT_TIMEOUT: Duration = Duration::from_millis(20);
/// Fail-open write timeout: 50ms (spec §3.4).
pub const IPC_WRITE_TIMEOUT: Duration = Duration::from_millis(50);
/// Circuit breaker silent cooldown: 3 seconds (spec §3.4).
pub const CIRCUIT_BREAKER_COOLDOWN: Duration = Duration::from_secs(3);

/// Protocol selection mode for `glint-tap` (`--protocol auto|mcp|acp`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TapProtocolMode {
    #[default]
    Auto,
    Mcp,
    Acp,
}

impl std::str::FromStr for TapProtocolMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "mcp" => Ok(Self::Mcp),
            "acp" => Ok(Self::Acp),
            other => Err(format!(
                "invalid protocol '{other}' (expected auto, mcp, or acp)"
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub struct TapConfig {
    pub client: String,
    pub server: String,
    pub ipc_port: u16,
    pub pretty: bool,
    pub protocol_mode: TapProtocolMode,
    pub command: String,
    pub args: Vec<String>,
}

/// Run the zero-blocking stdio MCP/ACP tap wrapper and return the child process exit code.
pub async fn run_tap(cfg: TapConfig) -> i32 {
    let mut cmd = build_child_command(&cfg.command, &cfg.args);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Spec §3.4: child stderr inherits directly so errors/diagnostics stay untouched
        .stderr(Stdio::inherit())
        // Spec §3.4: kill_on_drop prevents orphan child processes
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[glint-tap] failed to spawn '{}': {}", cfg.command, e);
            return 127;
        }
    };

    let mut child_stdin = match child.stdin.take() {
        Some(s) => s,
        None => return 1,
    };
    let child_stdout = match child.stdout.take() {
        Some(s) => s,
        None => return 1,
    };

    // Bounded 256-frame channel — producers strictly call `try_send()` so stdio NEVER blocks!
    let (ipc_tx, ipc_rx) = mpsc::channel::<TapPacket>(IPC_CHANNEL_CAPACITY);

    // Spawn Fail-Open TCP reporter with 20ms connect / 50ms write / 3s cooldown circuit breaker
    let ipc_port = cfg.ipc_port;
    let reporter_handle = tokio::spawn(async move {
        ipc_reporter_loop(ipc_port, ipc_rx).await;
    });

    // Shared request timer table for `--pretty` standalone duration pairing (spec §3.4)
    let pretty_timers: Arc<Mutex<HashMap<String, (Instant, String)>>> =
        Arc::new(Mutex::new(HashMap::new()));
    // Sticky auto-detected protocol (0 = unset/MCP, 1 = ACP) so JSON-RPC responses stay tagged ACP
    let sticky_protocol = Arc::new(AtomicU8::new(match cfg.protocol_mode {
        TapProtocolMode::Acp => 1,
        _ => 0,
    }));

    // Task 1: Parent STDIN -> Child STDIN (ClientToServer)
    let tx_c2s = ipc_tx.clone();
    let cfg_c2s = cfg.clone();
    let timers_c2s = Arc::clone(&pretty_timers);
    let proto_c2s = Arc::clone(&sticky_protocol);
    let c2s_task = tokio::spawn(async move {
        let mut reader = BufReader::new(tokio::io::stdin());
        let mut buf = Vec::with_capacity(4096);
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf).await {
                Ok(0) => break,
                Ok(_) => {
                    // ZERO-BLOCKING FORWARD FIRST: write_all + flush immediately before any parsing!
                    if child_stdin.write_all(&buf).await.is_err() {
                        break;
                    }
                    let _ = child_stdin.flush().await;

                    if let Some(pkt) = build_tap_packet_with_mode(
                        &cfg_c2s.client,
                        &cfg_c2s.server,
                        TapDirection::ClientToServer,
                        cfg_c2s.protocol_mode,
                        Some(&proto_c2s),
                        &buf,
                    ) {
                        if cfg_c2s.pretty {
                            log_pretty_packet(&pkt, &timers_c2s);
                        }
                        // Non-blocking try_send: drops on backpressure, never blocks stdio
                        let _ = tx_c2s.try_send(pkt);
                    }
                }
                Err(_) => break,
            }
        }
        let _ = child_stdin.shutdown().await;
    });

    // Task 2: Child STDOUT -> Parent STDOUT (ServerToClient)
    let tx_s2c = ipc_tx.clone();
    let cfg_s2c = cfg.clone();
    let timers_s2c = Arc::clone(&pretty_timers);
    let proto_s2c = Arc::clone(&sticky_protocol);
    let s2c_task = tokio::spawn(async move {
        let mut reader = BufReader::new(child_stdout);
        let mut stdout = tokio::io::stdout();
        let mut buf = Vec::with_capacity(4096);
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf).await {
                Ok(0) => break,
                Ok(_) => {
                    // ZERO-BLOCKING FORWARD FIRST: write_all + flush immediately!
                    if stdout.write_all(&buf).await.is_err() {
                        break;
                    }
                    let _ = stdout.flush().await;

                    if let Some(pkt) = build_tap_packet_with_mode(
                        &cfg_s2c.client,
                        &cfg_s2c.server,
                        TapDirection::ServerToClient,
                        cfg_s2c.protocol_mode,
                        Some(&proto_s2c),
                        &buf,
                    ) {
                        if cfg_s2c.pretty {
                            log_pretty_packet(&pkt, &timers_s2c);
                        }
                        let _ = tx_s2c.try_send(pkt);
                    }
                }
                Err(_) => break,
            }
        }
        let _ = stdout.flush().await;
    });

    // Wait for child process exit & stdout drain
    let status = child.wait().await;
    let _ = s2c_task.await;
    c2s_task.abort();
    drop(ipc_tx);
    let _ = tokio::time::timeout(Duration::from_millis(100), reporter_handle).await;

    status.ok().and_then(|s| s.code()).unwrap_or(0)
}

/// Resolve command path via `which`; on Windows wrap `.cmd`/`.bat` with `cmd /C` + `CREATE_NO_WINDOW` (spec §3.4).
pub fn build_child_command(program: &str, args: &[String]) -> Command {
    let resolved = which::which(program)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| program.to_string());

    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let lower = resolved.to_ascii_lowercase();
        let mut cmd = if lower.ends_with(".cmd") || lower.ends_with(".bat") {
            let mut c = Command::new("cmd");
            c.arg("/C").arg(&resolved).args(args);
            c
        } else {
            let mut c = Command::new(&resolved);
            c.args(args);
            c
        };
        cmd.creation_flags(CREATE_NO_WINDOW);
        cmd
    }

    #[cfg(not(windows))]
    {
        let mut cmd = Command::new(&resolved);
        cmd.args(args);
        cmd
    }
}

/// Detect whether a JSON-RPC frame belongs to ACP (Zed/JetBrains Agent Client Protocol) vs MCP.
pub fn detect_tap_protocol(
    mode: TapProtocolMode,
    method: Option<&str>,
    parsed: Option<&Value>,
    sticky: Option<&AtomicU8>,
) -> TapProtocol {
    match mode {
        TapProtocolMode::Mcp => return TapProtocol::Mcp,
        TapProtocolMode::Acp => return TapProtocol::Acp,
        TapProtocolMode::Auto => {}
    }

    let is_acp_method = method
        .map(|m| {
            m.starts_with("session/")
                || m.starts_with("fs/")
                || m.starts_with("terminal/")
                || m == "authenticate"
        })
        .unwrap_or(false);

    let is_acp_init = parsed
        .map(|v| {
            // ACP `initialize` uses integer `protocolVersion: 1` and `clientCapabilities.fs` / `agentCapabilities.loadSession`
            let params_proto_int = v
                .pointer("/params/protocolVersion")
                .map(|p| p.is_u64() || p.is_i64())
                .unwrap_or(false);
            let result_proto_int = v
                .pointer("/result/protocolVersion")
                .map(|p| p.is_u64() || p.is_i64())
                .unwrap_or(false);
            let has_acp_caps = v.pointer("/params/clientCapabilities/fs").is_some()
                || v.pointer("/result/agentCapabilities/loadSession").is_some()
                || v.pointer("/params/update/sessionUpdate").is_some();
            params_proto_int || result_proto_int || has_acp_caps
        })
        .unwrap_or(false);

    if is_acp_method || is_acp_init {
        if let Some(flag) = sticky {
            flag.store(1, Ordering::Relaxed);
        }
        return TapProtocol::Acp;
    }

    if let Some(flag) = sticky {
        if flag.load(Ordering::Relaxed) == 1 {
            return TapProtocol::Acp;
        }
    }
    TapProtocol::Mcp
}

/// Lightweight extraction of `method`, `rpc_id`, and protocol (auto MCP/ACP) + >256KB Zstd temp file offload.
pub fn build_tap_packet(
    client: &str,
    server: &str,
    direction: TapDirection,
    raw_line: &[u8],
) -> Option<TapPacket> {
    build_tap_packet_with_mode(
        client,
        server,
        direction,
        TapProtocolMode::Auto,
        None,
        raw_line,
    )
}

pub fn build_tap_packet_with_mode(
    client: &str,
    server: &str,
    direction: TapDirection,
    mode: TapProtocolMode,
    sticky: Option<&AtomicU8>,
    raw_line: &[u8],
) -> Option<TapPacket> {
    let trimmed = std::str::from_utf8(raw_line).ok()?.trim();
    if trimmed.is_empty() {
        return None;
    }

    let payload_bytes = trimmed.len();
    let parsed = serde_json::from_str::<Value>(trimmed).ok();
    let method = parsed
        .as_ref()
        .and_then(|v| v.get("method"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let rpc_id = parsed.as_ref().and_then(|v| v.get("id")).cloned();
    let protocol = detect_tap_protocol(mode, method.as_deref(), parsed.as_ref(), sticky);

    let (raw_json, blob_path) = if payload_bytes > TAP_OFFLOAD_THRESHOLD_BYTES {
        match offload_large_payload(trimmed.as_bytes()) {
            Ok(path) => (None, Some(path.to_string_lossy().into_owned())),
            Err(_) => (
                Some(glint_protocol::truncate_utf8_preview(trimmed, 8192)),
                None,
            ),
        }
    } else {
        (Some(trimmed.to_string()), None)
    };

    Some(TapPacket {
        ts_ms: chrono::Utc::now().timestamp_millis(),
        client: client.to_string(),
        server: server.to_string(),
        direction,
        protocol,
        method,
        rpc_id,
        payload_bytes,
        raw_json,
        blob_path,
    })
}

fn offload_large_payload(raw: &[u8]) -> std::io::Result<PathBuf> {
    let tmp_dir = directories::BaseDirs::new()
        .map(|d| d.home_dir().join(".glint").join("tmp"))
        .unwrap_or_else(|| std::env::temp_dir().join("glint-tmp"));
    std::fs::create_dir_all(&tmp_dir)?;
    let hash = sha256_hex(raw);
    let path = tmp_dir.join(format!("{hash}.zst"));
    if !path.exists() {
        let compressed = zstd::bulk::compress(raw, 3)?;
        std::fs::write(&path, compressed)?;
    }
    Ok(path)
}

/// Fail-Open circuit breaker loop (spec §3.4):
/// - 20ms connect timeout, 50ms write timeout, `set_nodelay(true)`.
/// - Immediately enters 3-second silent cooldown on failure; auto-recovers within 3s when Glint starts.
async fn ipc_reporter_loop(port: u16, mut rx: mpsc::Receiver<TapPacket>) {
    let addr = format!("127.0.0.1:{port}");
    let mut stream: Option<TcpStream> = None;
    let mut cooldown_until: Option<Instant> = None;

    while let Some(pkt) = rx.recv().await {
        if let Some(until) = cooldown_until {
            if Instant::now() < until {
                continue;
            }
            cooldown_until = None;
        }

        if stream.is_none() {
            match tokio::time::timeout(IPC_CONNECT_TIMEOUT, TcpStream::connect(&addr)).await {
                Ok(Ok(s)) => {
                    let _ = s.set_nodelay(true);
                    stream = Some(s);
                }
                _ => {
                    cooldown_until = Some(Instant::now() + CIRCUIT_BREAKER_COOLDOWN);
                    continue;
                }
            }
        }

        let Ok(line) = IpcEnvelope::Tap(pkt).to_ndjson_line() else {
            continue;
        };

        if let Some(s) = stream.as_mut() {
            let write_res =
                tokio::time::timeout(IPC_WRITE_TIMEOUT, s.write_all(line.as_bytes())).await;
            match write_res {
                Ok(Ok(())) => {}
                _ => {
                    stream = None;
                    cooldown_until = Some(Instant::now() + CIRCUIT_BREAKER_COOLDOWN);
                }
            }
        }
    }
}

/// Standalone Open-Source `--pretty` logger to `stderr` with `owo-colors`, ACP/MCP badges & `rpc_id` latency pairing.
fn log_pretty_packet(
    pkt: &TapPacket,
    timers: &Arc<Mutex<HashMap<String, (Instant, String)>>>,
) {
    let rpc_key = pkt.rpc_id.as_ref().map(|v| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    });
    let size_label = format_bytes(pkt.payload_bytes);
    let ts = chrono::Local::now().format("%H:%M:%S%.3f");
    let proto_badge = match pkt.protocol {
        TapProtocol::Acp => "[ACP]".magenta().bold().to_string(),
        TapProtocol::Mcp => "[MCP]".blue().bold().to_string(),
    };
    let parsed_json = pkt
        .raw_json
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok());

    match pkt.direction {
        TapDirection::ClientToServer => {
            let method = pkt.method.as_deref().unwrap_or("request");
            let detail = extract_pretty_detail(pkt.protocol, parsed_json.as_ref());
            let display_method = match &detail {
                Some(d) => format!("{method}({d})"),
                None => method.to_string(),
            };
            if let Some(id) = &rpc_key {
                if let Ok(mut map) = timers.lock() {
                    map.insert(id.clone(), (Instant::now(), display_method.clone()));
                }
            }
            eprintln!(
                "{} {} {} {} {} {} {}",
                ts.to_string().dimmed(),
                proto_badge,
                format!("[{}]", pkt.server).cyan().bold(),
                "->".bright_blue().bold(),
                display_method.bright_white().bold(),
                rpc_key
                    .as_deref()
                    .map(|id| format!("#{id}"))
                    .unwrap_or_default()
                    .dimmed(),
                size_label.yellow()
            );
        }
        TapDirection::ServerToClient => {
            let paired = rpc_key
                .as_ref()
                .and_then(|id| timers.lock().ok()?.remove(id));
            let is_err = pkt
                .raw_json
                .as_deref()
                .map(|s| s.contains("\"error\"") || s.contains("\"isError\":true"))
                .unwrap_or(false);

            let (label, dur_str) = match paired {
                Some((started, req_method)) => (
                    req_method,
                    format!("{}ms", started.elapsed().as_millis()),
                ),
                None => {
                    let base = pkt.method.clone().unwrap_or_else(|| "response".into());
                    let detail = extract_pretty_detail(pkt.protocol, parsed_json.as_ref());
                    let full = match detail {
                        Some(d) => format!("{base}({d})"),
                        None => base,
                    };
                    (full, "-".into())
                }
            };

            let arrow = if is_err {
                "<- ERR".bright_red().bold().to_string()
            } else {
                "<- OK".bright_green().bold().to_string()
            };
            let size_colored = if pkt.payload_bytes > 16 * 1024 {
                size_label.bright_red().bold().to_string()
            } else {
                size_label.dimmed().to_string()
            };

            eprintln!(
                "{} {} {} {} {} {} {} ({})",
                ts.to_string().dimmed(),
                proto_badge,
                format!("[{}]", pkt.server).cyan().bold(),
                arrow,
                label.white(),
                rpc_key
                    .as_deref()
                    .map(|id| format!("#{id}"))
                    .unwrap_or_default()
                    .dimmed(),
                size_colored,
                dur_str.magenta().bold()
            );
        }
    }
}

fn extract_pretty_detail(protocol: TapProtocol, val: Option<&Value>) -> Option<String> {
    let v = val?;
    match protocol {
        TapProtocol::Acp => {
            if let Some(p) = v.pointer("/params/path").and_then(|x| x.as_str()) {
                return Some(p.to_string());
            }
            if let Some(cmd) = v.pointer("/params/command").and_then(|x| x.as_str()) {
                return Some(cmd.to_string());
            }
            if let Some(upd) = v
                .pointer("/params/update/sessionUpdate")
                .and_then(|x| x.as_str())
            {
                return Some(upd.to_string());
            }
            if let Some(title) = v
                .pointer("/params/toolCall/title")
                .and_then(|x| x.as_str())
            {
                return Some(title.to_string());
            }
            None
        }
        TapProtocol::Mcp => {
            if let Some(name) = v.pointer("/params/name").and_then(|x| x.as_str()) {
                return Some(name.to_string());
            }
            if let Some(rt) = v.pointer("/result/resultType").and_then(|x| x.as_str()) {
                return Some(format!("resultType={rt}"));
            }
            if let Some(uri) = v
                .pointer("/result/_meta/ui/resourceUri")
                .and_then(|x| x.as_str())
            {
                return Some(uri.to_string());
            }
            None
        }
    }
}

fn format_bytes(b: usize) -> String {
    if b >= 1024 * 1024 {
        format!("{:.1}MB", b as f64 / (1024.0 * 1024.0))
    } else if b >= 1024 {
        format!("{:.1}KB", b as f64 / 1024.0)
    } else {
        format!("{b}B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tap_packet_extraction_and_large_payload_offload() {
        let small =
            br#"{"jsonrpc":"2.0","id":42,"method":"tools/call","params":{"name":"fetch_html"}}"#;
        let pkt = build_tap_packet("claude-code", "browser", TapDirection::ClientToServer, small)
            .unwrap();
        assert_eq!(pkt.protocol, TapProtocol::Mcp);
        assert_eq!(pkt.method.as_deref(), Some("tools/call"));
        assert_eq!(pkt.rpc_id, Some(serde_json::json!(42)));
        assert!(pkt.raw_json.is_some());
        assert!(pkt.blob_path.is_none());

        // > 256KB payload offloads to compressed Zstd temp file
        let big_content = "A".repeat(TAP_OFFLOAD_THRESHOLD_BYTES + 1024);
        let big_json = format!(r#"{{"jsonrpc":"2.0","id":42,"result":"{big_content}"}}"#);
        let big_pkt = build_tap_packet(
            "claude-code",
            "browser",
            TapDirection::ServerToClient,
            big_json.as_bytes(),
        )
        .unwrap();
        assert!(big_pkt.raw_json.is_none());
        let path = big_pkt.blob_path.expect("expected blob offload path");
        assert!(std::path::Path::new(&path).exists());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn test_acp_auto_detection_and_sticky_response_tagging() {
        let sticky = AtomicU8::new(0);
        let req = br#"{"jsonrpc":"2.0","id":7,"method":"fs/read_text_file","params":{"sessionId":"s1","path":"src/main.rs"}}"#;
        let pkt_req = build_tap_packet_with_mode(
            "zed",
            "claude-acp",
            TapDirection::ClientToServer,
            TapProtocolMode::Auto,
            Some(&sticky),
            req,
        )
        .unwrap();
        assert_eq!(pkt_req.protocol, TapProtocol::Acp);
        assert_eq!(pkt_req.method.as_deref(), Some("fs/read_text_file"));

        // Server response lacks `method`, yet stays tagged ACP via sticky flag
        let resp = br#"{"jsonrpc":"2.0","id":7,"result":{"content":"fn main() {}"}}"#;
        let pkt_resp = build_tap_packet_with_mode(
            "zed",
            "claude-acp",
            TapDirection::ServerToClient,
            TapProtocolMode::Auto,
            Some(&sticky),
            resp,
        )
        .unwrap();
        assert_eq!(pkt_resp.protocol, TapProtocol::Acp);
    }
}
