use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use glint_platform::{
    audit_workspace_context, discover_all_clients, install_root_ca, recover_stale_system_proxy,
    run_proxy_watchdog, AuditSeverity, ClientKind, SystemProxyGuard, TakeoverManager,
};
use glint_protocol::{
    build_eval_snapshot, export_session_otlp_json, export_turn_markdown, Provider,
    ReplayBatchEvent, StreamPatch, TapProtocol,
};
use glint_proxy::ca::{default_glint_dir, CertificateAuthority};
use glint_proxy::{ProxyEngine, DEFAULT_IPC_PORT, DEFAULT_OTLP_PORT, DEFAULT_PROXY_PORT};
use glint_replay::{ReplayManager, ReplayRequest, ReplayTarget};
use glint_storage::{GlintStorage, DEFAULT_MAX_STORAGE_BYTES, DEFAULT_RETENTION_DAYS};
use glint_tap::{run_tap, TapConfig, TapProtocolMode};
use glint_tree::TreeIndex;
use owo_colors::OwoColorize;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;

#[derive(Parser, Debug)]
#[command(
    name = "glint",
    version,
    about = "Glint — See inside your AI Agents. Local-First AI Agent, MCP 2026-07-28, ACP, A2A, AG-UI & OTel Debugger."
)]
struct Cli {
    /// Glint data directory (defaults to ~/.glint)
    #[arg(long, global = true, env = "GLINT_HOME")]
    home: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Start local LLM/WS/A2A/AG-UI proxy (:9090), MCP/ACP/Hook IPC (:9091), and OTLP receiver (:4318)
    Proxy {
        #[arg(long, default_value_t = DEFAULT_PROXY_PORT)]
        port: u16,
        #[arg(long, default_value_t = DEFAULT_IPC_PORT)]
        ipc_port: u16,
        /// Local OTLP/HTTP JSON receiver port (set 0 to disable standalone port; /otlp/v1/traces stays active on proxy port)
        #[arg(long, default_value_t = DEFAULT_OTLP_PORT)]
        otlp_port: u16,
        /// Additional custom LLM domains / base URLs to include in MITM SNI allowlist
        #[arg(long = "sni-allow")]
        sni_allow: Vec<String>,
        /// Also enable OS system proxy (automatically restored on exit via guard/watchdog)
        #[arg(long, default_value_t = false)]
        system_proxy: bool,
        /// Print live colored trace events to stderr
        #[arg(long, default_value_t = true)]
        pretty: bool,
    },

    /// Wrap any stdio MCP or ACP server with zero-blocking passthrough and optional --pretty colored logs
    Tap {
        #[arg(long, default_value = "mcp-client", env = "GLINT_CLIENT")]
        client: String,
        #[arg(long, default_value = "mcp-server", env = "GLINT_SERVER")]
        server: String,
        #[arg(long, default_value_t = DEFAULT_IPC_PORT, env = "GLINT_IPC_PORT")]
        port: u16,
        /// Protocol mode: auto (detects MCP vs ACP), mcp, or acp
        #[arg(long, default_value = "auto", env = "GLINT_TAP_PROTOCOL")]
        protocol: TapProtocolMode,
        #[arg(long, default_value_t = false)]
        pretty: bool,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },

    /// Audit workspace AGENTS.md, CLAUDE.md, .cursorrules, SKILL.md, and Agent Plugins 1.0 for token bloat & silent shadowing
    Audit {
        /// Target workspace directory (defaults to current directory)
        #[arg(default_value = ".")]
        workspace: PathBuf,
        /// Output raw JSON report
        #[arg(long, default_value_t = false)]
        json: bool,
    },

    /// Replay a captured turn concurrently across one or more models with optional Mock Tool Results
    Replay {
        /// Captured turn ID (or prefix) to replay
        turn_id: String,
        /// Target models in `provider:model` format (e.g. `anthropic:claude-3-7-sonnet`, `openai:gpt-5.2`, `ollama:llama3.2`)
        #[arg(long = "model", short = 'm', required = true)]
        models: Vec<String>,
        /// Override system prompt text
        #[arg(long)]
        system: Option<String>,
        /// Mock tool results in `tool_call_id=replacement_text` format
        #[arg(long = "mock-tool")]
        mock_tools: Vec<String>,
        /// Mute historical message indices (0-based)
        #[arg(long = "mute")]
        muted_indices: Vec<usize>,
        /// Optional custom base URL for target requests
        #[arg(long)]
        base_url: Option<String>,
        /// Optional API key override (otherwise uses provider env var)
        #[arg(long)]
        api_key: Option<String>,
    },

    /// Manage Glint's local Root CA certificate and Python/Node.js terminal env snippets
    Ca {
        #[arg(long, default_value_t = DEFAULT_PROXY_PORT)]
        port: u16,
        /// Install Glint Root CA into OS trust store (macOS Keychain / Windows CurrentUser Root)
        #[arg(long, default_value_t = false)]
        install: bool,
        /// Print copy-pasteable terminal env variables (HTTPS_PROXY, SSL_CERT_FILE, NODE_EXTRA_CA_CERTS)
        #[arg(long, default_value_t = false)]
        print_env: bool,
    },

    /// Discover, atomically take over, or restore AI client configs (Claude Code, Antigravity, Claude Desktop, Cursor, VS Code, Codex, Goose, Agent Plugins 1.0)
    Takeover {
        /// Action: status | apply | restore
        #[arg(default_value = "status")]
        action: String,
        /// Target client: claude-code | antigravity | claude-desktop | cursor | vscode | codex | goose | agent-plugin | all
        #[arg(long, default_value = "all")]
        target: String,
        /// Optional extra project/workspace directories to include
        #[arg(long = "project")]
        projects: Vec<PathBuf>,
        #[arg(long, default_value_t = DEFAULT_PROXY_PORT)]
        port: u16,
        #[arg(long, default_value_t = DEFAULT_IPC_PORT)]
        ipc_port: u16,
    },

    /// Export a captured turn/session as sanitized Markdown, Local Eval Snapshot JSON, or OTel GenAI OTLP JSON
    Export {
        /// Turn ID (or Session ID when --format otlp)
        turn_id: String,
        /// Format: markdown | eval | otlp
        #[arg(long, default_value = "markdown")]
        format: String,
        /// Apply regex secret/PII redaction (default: true)
        #[arg(long, default_value_t = true)]
        redact: bool,
        /// For --format otlp: include redacted prompt/response text (default: false per OTel GenAI privacy guidance)
        #[arg(long, default_value_t = false)]
        include_prompts: bool,
        /// Output file path (prints to stdout if omitted)
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    /// Show SQLite+Zstd storage statistics, recent turns, and run retention cleanup
    Stats {
        /// Run retention policy cleanup (default 30 days / 2GB)
        #[arg(long, default_value_t = false)]
        cleanup: bool,
    },

    /// Internal watchdog process monitoring parent PID to auto-restore OS system proxy on crash
    #[command(hide = true)]
    Watchdog {
        #[arg(long)]
        parent_pid: u32,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let glint_dir = cli.home.unwrap_or_else(default_glint_dir);

    match cli.command {
        Commands::Tap {
            client,
            server,
            port,
            protocol,
            pretty,
            cmd,
        } => {
            let code = run_tap(TapConfig {
                client,
                server,
                ipc_port: port,
                pretty,
                protocol_mode: protocol,
                command: cmd[0].clone(),
                args: cmd[1..].to_vec(),
            })
            .await;
            std::process::exit(code);
        }

        Commands::Audit { workspace, json } => {
            let report = audit_workspace_context(&workspace);
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
                return Ok(());
            }
            eprintln!(
                "{} {}",
                "Glint Workspace Context & Skills Auditor".bright_cyan().bold(),
                format!("({})", report.workspace_path).dimmed()
            );
            eprintln!(
                "  Files: {}  |  Always-Loaded: {} tok/turn  |  Skills Catalog: {} tok  |  Skills Body: {} tok  |  AGENTS.md: {:.1}/32.0 KiB\n",
                report.total_files,
                report.always_loaded_tokens.to_string().bright_white().bold(),
                report.skills_catalog_tokens,
                report.skills_body_tokens,
                report.codex_agents_bytes as f64 / 1024.0
            );
            for f in &report.files {
                let tag = if f.always_loaded {
                    "ALWAYS".bright_yellow().to_string()
                } else {
                    "LAZY  ".dimmed().to_string()
                };
                eprintln!(
                    "  [{}] {:<36} {:<26} {:>6} tok ({} B)",
                    tag,
                    f.relative_path.bright_white(),
                    f.kind_label.cyan(),
                    f.estimated_tokens,
                    f.byte_size
                );
            }
            if !report.issues.is_empty() {
                eprintln!("\n{}", "Diagnostics:".bright_white().bold());
                for issue in &report.issues {
                    let sev = match issue.severity {
                        AuditSeverity::Critical => "CRITICAL".bright_red().bold().to_string(),
                        AuditSeverity::Warning => "WARNING ".bright_yellow().bold().to_string(),
                        AuditSeverity::Info => "INFO    ".bright_blue().bold().to_string(),
                    };
                    eprintln!("  [{}] [{}] {}", sev, issue.code.cyan(), issue.title.bold());
                    eprintln!("      {}", issue.detail.dimmed());
                }
            } else {
                eprintln!(
                    "\n  {} No shadowing, truncation, or skill budget issues detected.",
                    "✓".bright_green().bold()
                );
            }
            Ok(())
        }

        Commands::Watchdog { parent_pid } => {
            run_proxy_watchdog(parent_pid, &glint_dir);
            Ok(())
        }

        Commands::Proxy {
            port,
            ipc_port,
            otlp_port,
            sni_allow,
            system_proxy,
            pretty,
        } => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "info,hyper=warn,reqwest=warn".into()),
                )
                .with_writer(std::io::stderr)
                .init();

            let _ = recover_stale_system_proxy(&glint_dir);
            let db_path = glint_dir.join("glint.db");
            let storage = Arc::new(GlintStorage::open(&db_path)?);
            let _ =
                storage.enforce_retention_policy(DEFAULT_RETENTION_DAYS, DEFAULT_MAX_STORAGE_BYTES);

            let tree = Arc::new(TreeIndex::new());
            let engine = ProxyEngine::new(glint_dir.clone(), Arc::clone(&storage), tree)?;
            for d in &sni_allow {
                engine.sni.add_domain(d);
            }

            let proxy_addr = SocketAddr::from(([127, 0, 0, 1], port));
            let ipc_addr = SocketAddr::from(([127, 0, 0, 1], ipc_port));
            let otlp_addr = if otlp_port > 0 {
                Some(SocketAddr::from(([127, 0, 0, 1], otlp_port)))
            } else {
                None
            };
            let running = engine.start_with_otlp(proxy_addr, ipc_addr, otlp_addr).await?;

            // Enable system proxy with RAII guard if requested
            let _sys_guard = if system_proxy {
                Some(SystemProxyGuard::enable(&glint_dir, "127.0.0.1", port)?)
            } else {
                None
            };

            eprintln!(
                "{} {}",
                "Glint v2.0".bright_cyan().bold(),
                "— See inside your AI Agents.".dimmed()
            );
            eprintln!(
                "  Proxy:   {}",
                format!("http://{}", running.proxy_addr).bright_green()
            );
            eprintln!(
                "  IPC:     {}",
                format!("tcp://{}", running.ipc_addr).bright_green()
            );
            if let Some(otlp) = running.otlp_addr {
                eprintln!(
                    "  OTLP:    {}",
                    format!("http://{otlp}/v1/traces").bright_green()
                );
            }
            eprintln!(
                "  Routes:  /proxy/{{anthropic|openai|open-responses|gemini|ollama|ag-ui}}  /mcp-proxy  /a2a-proxy  /otlp/v1/traces"
            );
            eprintln!(
                "  Root CA: {}",
                engine.ca.ca_cert_path().display().to_string().dimmed()
            );
            eprintln!("  Press Ctrl+C to stop.\n");

            if pretty {
                let mut rx = engine.subscribe();
                tokio::spawn(async move {
                    while let Ok(patch) = rx.recv().await {
                        match patch {
                            StreamPatch::TurnMetaUpdated { summary, .. } => {
                                let cache_badge = if summary.usage.cached_input_tokens > 0 {
                                    format!(
                                        " ⚡{:.0}%",
                                        summary.usage.cache_hit_ratio() * 100.0
                                    )
                                    .bright_green()
                                    .to_string()
                                } else {
                                    String::new()
                                };
                                let spike_badge = if summary.token_spike {
                                    " [SPIKE]".bright_yellow().bold().to_string()
                                } else {
                                    String::new()
                                };
                                let sec_badge = if summary.security_alert_count > 0 {
                                    format!(" [OWASP:{}]", summary.security_alert_count)
                                        .bright_red()
                                        .bold()
                                        .to_string()
                                } else {
                                    String::new()
                                };
                                eprintln!(
                                    "{} {} {} in:{} out:{} ttft:{}ms total:{}ms ${:.5}{}{}{}",
                                    "[LLM]".bright_cyan().bold(),
                                    summary.provider.display_name().bright_white(),
                                    summary.model.cyan(),
                                    summary.usage.input_tokens,
                                    summary.usage.output_tokens,
                                    summary.ttft_ms,
                                    summary.total_ms,
                                    summary.cost_usd,
                                    cache_badge,
                                    spike_badge,
                                    sec_badge
                                );
                            }
                            StreamPatch::McpEventAdded { event } => {
                                let badge = match event.protocol {
                                    TapProtocol::Acp => "[ACP]".magenta().bold().to_string(),
                                    TapProtocol::Mcp => "[MCP]".bright_magenta().bold().to_string(),
                                };
                                eprintln!(
                                    "{} [{}] {} {} {} ({}B{})",
                                    badge,
                                    event.server_name.cyan(),
                                    event.direction.arrow(),
                                    event.method.bright_white(),
                                    event.tool_name.as_deref().unwrap_or(""),
                                    event.payload_bytes,
                                    event
                                        .duration_ms
                                        .map(|d| format!(" · {d}ms"))
                                        .unwrap_or_default()
                                );
                            }
                            StreamPatch::A2aEventAdded { event } => {
                                eprintln!(
                                    "{} [{}] {} state={} artifacts={}",
                                    "[A2A]".bright_blue().bold(),
                                    event.agent_name.as_deref().unwrap_or("remote-agent").cyan(),
                                    event.operation.bright_white(),
                                    event.task_state.as_str().bright_green(),
                                    event.artifact_count
                                );
                            }
                            StreamPatch::AgUiEventAdded { event } => {
                                let badge = if event.is_a2ui {
                                    "[A2UI]".bright_purple().bold().to_string()
                                } else {
                                    "[AG-UI]".bright_blue().bold().to_string()
                                };
                                eprintln!(
                                    "{} {} {}",
                                    badge,
                                    event.event_type.bright_white(),
                                    event.preview.as_deref().unwrap_or("").dimmed()
                                );
                            }
                            StreamPatch::HookEventAdded { event } => {
                                eprintln!(
                                    "{} [{}] {:?} {}",
                                    "[HOOK]".bright_yellow().bold(),
                                    event.client,
                                    event.event_type,
                                    event.tool_name.as_deref().unwrap_or("")
                                );
                            }
                            _ => {}
                        }
                    }
                });
            }

            tokio::signal::ctrl_c().await?;
            eprintln!("\nShutting down Glint proxy...");
            running.shutdown();
            Ok(())
        }

        Commands::Replay {
            turn_id,
            models,
            system,
            mock_tools,
            muted_indices,
            base_url,
            api_key,
        } => {
            let db_path = glint_dir.join("glint.db");
            let storage = Arc::new(GlintStorage::open(&db_path)?);
            let replay = Arc::new(ReplayManager::new(Arc::clone(&storage)));

            let mut mock_map = HashMap::new();
            for entry in mock_tools {
                if let Some((k, v)) = entry.split_once('=') {
                    mock_map.insert(k.to_string(), v.to_string());
                }
            }

            let mut targets = Vec::new();
            for (idx, spec) in models.iter().enumerate() {
                let (prov_str, model_name) = spec
                    .split_once(':')
                    .ok_or_else(|| anyhow!("model must be in provider:model format, got '{spec}'"))?;
                let provider = prov_str.parse::<Provider>().map_err(|e| anyhow!(e))?;
                targets.push(ReplayTarget {
                    target_id: format!("t{idx}"),
                    provider,
                    model: model_name.to_string(),
                    base_url: base_url.clone(),
                    api_key: api_key.clone(),
                    extra_headers: HashMap::new(),
                    max_tokens: None,
                    temperature: None,
                });
            }

            let system_blocks = system.map(|s| vec![glint_protocol::ContentBlock::text(s)]);
            let req = ReplayRequest {
                job_id: uuid::Uuid::new_v4().to_string(),
                source_turn_id: turn_id,
                system_blocks,
                input_messages: None,
                tools: None,
                mock_tool_results: mock_map,
                muted_indices,
                targets,
            };

            let (tx, mut rx) = mpsc::channel::<ReplayBatchEvent>(256);
            let job_id = replay.start_replay(req, tx)?;
            eprintln!("Started multi-model replay job {}\n", job_id.cyan());

            while let Some(ev) = rx.recv().await {
                match ev {
                    ReplayBatchEvent::Started {
                        target_id,
                        provider,
                        model,
                        ..
                    } => {
                        eprintln!(
                            "{} [{}] {} / {}",
                            "▶".bright_blue(),
                            target_id,
                            provider.display_name(),
                            model.bright_white()
                        );
                    }
                    ReplayBatchEvent::Completed {
                        target_id, turn, ..
                    } => {
                        eprintln!(
                            "\n{} [{}] {} ({}) | TTFT {}ms · Total {}ms · {:.1} tok/s | in:{} out:{} | ${:.5}\n{}\n",
                            "✓".bright_green().bold(),
                            target_id,
                            turn.model.bright_white().bold(),
                            turn.provider.display_name(),
                            turn.timing.ttft_ms,
                            turn.timing.total_ms,
                            turn.timing.tps,
                            turn.usage.input_tokens,
                            turn.usage.output_tokens,
                            turn.cost_usd,
                            turn.output_message.combined_text()
                        );
                    }
                    ReplayBatchEvent::Error {
                        target_id, message, ..
                    } => {
                        eprintln!("{} [{}] {}", "✗".bright_red().bold(), target_id, message);
                    }
                    ReplayBatchEvent::Cancelled { .. } => {
                        eprintln!("{}", "Replay cancelled.".yellow());
                    }
                    ReplayBatchEvent::Delta { .. } => {}
                }
            }
            Ok(())
        }

        Commands::Ca {
            port,
            install,
            print_env,
        } => {
            let ca = CertificateAuthority::load_or_generate(&glint_dir)?;
            if install {
                let msg = install_root_ca(ca.ca_cert_path())?;
                println!("{msg}");
            }
            if print_env || !install {
                println!("# Glint Root CA: {}", ca.ca_cert_path().display());
                println!("{}", ca.terminal_env_snippet(port));
                println!("export OTEL_EXPORTER_OTLP_ENDPOINT=\"http://127.0.0.1:4318\"");
                println!("export OTEL_EXPORTER_OTLP_PROTOCOL=\"http/json\"");
            }
            Ok(())
        }

        Commands::Takeover {
            action,
            target,
            projects,
            port,
            ipc_port,
        } => {
            let mgr = TakeoverManager::new(glint_dir.clone(), port, ipc_port);
            let clients: Vec<ClientKind> = match target.as_str() {
                "claude-code" => vec![ClientKind::ClaudeCode],
                "antigravity" => vec![ClientKind::Antigravity],
                "claude-desktop" => vec![ClientKind::ClaudeDesktop],
                "cursor" => vec![ClientKind::Cursor],
                "vscode" => vec![ClientKind::VsCode],
                "codex" => vec![ClientKind::Codex],
                "goose" => vec![ClientKind::Goose],
                "agent-plugin" => vec![ClientKind::AgentPlugin],
                "all" => ClientKind::all().to_vec(),
                other => return Err(anyhow!("unknown target '{other}'")),
            };

            match action.as_str() {
                "status" => {
                    let taken = mgr.taken_over_paths();
                    let discovered = discover_all_clients(None, &projects, &taken);
                    println!("{}", serde_json::to_string_pretty(&discovered)?);
                }
                "apply" => {
                    let storage = GlintStorage::open(glint_dir.join("glint.db"))?;
                    for c in clients {
                        let res = mgr.takeover_client(c, &projects)?;
                        for (k, url) in &res.preserved_upstreams {
                            storage.save_upstream_route(k, url, c.as_str())?;
                        }
                        println!("{}", serde_json::to_string_pretty(&res)?);
                    }
                }
                "restore" => {
                    for c in clients {
                        let res = mgr.restore_client(c)?;
                        println!("{}", serde_json::to_string_pretty(&res)?);
                    }
                }
                other => {
                    return Err(anyhow!(
                        "unknown takeover action '{other}' (use status|apply|restore)"
                    ))
                }
            }
            Ok(())
        }

        Commands::Export {
            turn_id,
            format,
            redact,
            include_prompts,
            output,
        } => {
            let storage = GlintStorage::open(glint_dir.join("glint.db"))?;
            let rendered = match format.as_str() {
                "otlp" => {
                    // Allow passing either a session_id or a turn_id
                    let (session_id, turns, mcp_events) =
                        if let Some(turn) = storage.get_turn(&turn_id, false)? {
                            let sid = turn.session_id.clone();
                            let mcp = storage.list_session_mcp_events(&sid)?;
                            (sid, vec![turn], mcp)
                        } else {
                            let summaries = storage.list_session_turns(&turn_id)?;
                            if summaries.is_empty() {
                                return Err(anyhow!("turn or session '{turn_id}' not found"));
                            }
                            let mut full_turns = Vec::new();
                            for s in summaries {
                                if let Some(t) = storage.get_turn(&s.id, false)? {
                                    full_turns.push(t);
                                }
                            }
                            let mcp = storage.list_session_mcp_events(&turn_id)?;
                            (turn_id, full_turns, mcp)
                        };
                    let val =
                        export_session_otlp_json(&session_id, &turns, &mcp_events, include_prompts);
                    serde_json::to_string_pretty(&val)?
                }
                "eval" => {
                    let turn = storage
                        .get_turn(&turn_id, false)?
                        .ok_or_else(|| anyhow!("turn '{turn_id}' not found"))?;
                    serde_json::to_string_pretty(&build_eval_snapshot(&turn, redact))?
                }
                _ => {
                    let turn = storage
                        .get_turn(&turn_id, false)?
                        .ok_or_else(|| anyhow!("turn '{turn_id}' not found"))?;
                    export_turn_markdown(&turn, redact)
                }
            };
            if let Some(out_path) = output {
                std::fs::write(&out_path, rendered)?;
                eprintln!("Exported to {}", out_path.display());
            } else {
                println!("{rendered}");
            }
            Ok(())
        }

        Commands::Stats { cleanup } => {
            let storage = GlintStorage::open(glint_dir.join("glint.db"))?;
            if cleanup {
                let report = storage
                    .enforce_retention_policy(DEFAULT_RETENTION_DAYS, DEFAULT_MAX_STORAGE_BYTES)?;
                println!("Cleanup: {}", serde_json::to_string_pretty(&report)?);
            }
            let stats = storage.stats()?;
            let today_cost = storage.today_cost_usd()?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "today_cost_usd": today_cost,
                    "storage": stats,
                }))?
            );
            Ok(())
        }
    }
}
