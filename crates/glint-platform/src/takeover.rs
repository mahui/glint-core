use crate::discovery::{claude_desktop_config_path, vscode_user_mcp_path, ClientKind};
use glint_protocol::sha256_hex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum TakeoverError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("takeover error: {0}")]
    Message(String),
}

/// Record stored in `~/.glint/manifest.json` per patched file (spec §4.3).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub id: String,
    pub client: ClientKind,
    pub target_path: PathBuf,
    pub backup_path: Option<PathBuf>,
    pub existed_before: bool,
    pub orig_sha256: Option<String>,
    pub patched_sha256: String,
    pub injected_entries: Vec<String>,
    /// Preserves original 3rd-party `ANTHROPIC_BASE_URL` / `OPENAI_BASE_URL` so Glint relays to it.
    pub original_base_url: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TakeoverManifest {
    pub version: u32,
    pub entries: Vec<ManifestEntry>,
    /// Saved 3rd-party upstream routes discovered during takeover (`route_key -> base_url`).
    #[serde(default)]
    pub upstream_routes: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TakeoverResult {
    pub client: ClientKind,
    pub modified_files: Vec<PathBuf>,
    pub preserved_upstreams: HashMap<String, String>,
    pub messages: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreResult {
    pub client: ClientKind,
    pub exact_restored: Vec<PathBuf>,
    pub surgically_stripped: Vec<PathBuf>,
    pub removed_created_files: Vec<PathBuf>,
}

/// Manages atomic backup, strict idempotent injection, and smart two-phase restoration (spec §4.2 & §4.3).
pub struct TakeoverManager {
    glint_dir: PathBuf,
    home_dir: PathBuf,
    proxy_port: u16,
    ipc_port: u16,
    tap_bin: String,
    hook_bin: String,
}

impl TakeoverManager {
    pub fn new(glint_dir: PathBuf, proxy_port: u16, ipc_port: u16) -> Self {
        let home_dir = directories::BaseDirs::new()
            .map(|d| d.home_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        Self::with_home(glint_dir, home_dir, proxy_port, ipc_port)
    }

    pub fn with_home(glint_dir: PathBuf, home_dir: PathBuf, proxy_port: u16, ipc_port: u16) -> Self {
        let tap_bin = resolve_helper_binary("glint-tap");
        let hook_bin = resolve_helper_binary("glint-hook");
        Self {
            glint_dir,
            home_dir,
            proxy_port,
            ipc_port,
            tap_bin,
            hook_bin,
        }
    }

    fn manifest_path(&self) -> PathBuf {
        self.glint_dir.join("manifest.json")
    }

    fn backups_dir(&self) -> PathBuf {
        self.glint_dir.join("backups")
    }

    pub fn load_manifest(&self) -> Result<TakeoverManifest, TakeoverError> {
        let p = self.manifest_path();
        if !p.exists() {
            return Ok(TakeoverManifest {
                version: 2,
                entries: Vec::new(),
                upstream_routes: HashMap::new(),
            });
        }
        let raw = std::fs::read_to_string(&p)?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub fn save_manifest(&self, manifest: &TakeoverManifest) -> Result<(), TakeoverError> {
        std::fs::create_dir_all(&self.glint_dir)?;
        let bytes = serde_json::to_vec_pretty(manifest)?;
        atomic_write_bytes(&self.manifest_path(), &bytes)?;
        Ok(())
    }

    pub fn taken_over_paths(&self) -> HashSet<PathBuf> {
        self.load_manifest()
            .map(|m| m.entries.into_iter().map(|e| e.target_path).collect())
            .unwrap_or_default()
    }

    /// Execute one-click atomic, strictly idempotent takeover for a target AI client (spec §4.2 & §4.3 + v2.0).
    pub fn takeover_client(
        &self,
        client: ClientKind,
        project_dirs: &[PathBuf],
    ) -> Result<TakeoverResult, TakeoverError> {
        let mut manifest = self.load_manifest()?;
        let mut result = TakeoverResult {
            client,
            modified_files: Vec::new(),
            preserved_upstreams: HashMap::new(),
            messages: Vec::new(),
        };

        match client {
            ClientKind::ClaudeCode => {
                // 1. Global `~/.claude/settings.json`: ANTHROPIC_BASE_URL + Hooks
                let settings_path = self.home_dir.join(".claude").join("settings.json");
                self.patch_claude_settings(
                    &settings_path,
                    &mut manifest,
                    &mut result,
                    true,
                )?;

                // 2. Global `~/.claude.json`: mcpServers wrapping (if exists)
                let claude_json = self.home_dir.join(".claude.json");
                if claude_json.exists() {
                    self.patch_mcp_servers_file(
                        &claude_json,
                        ClientKind::ClaudeCode,
                        "claude-code",
                        "mcpServers",
                        &mut manifest,
                        &mut result,
                    )?;
                }

                // 3. Project-level configs (discovered from active CWDs or explicit project_dirs)
                for dir in project_dirs {
                    let local_settings = dir.join(".claude").join("settings.local.json");
                    if local_settings.exists() {
                        self.patch_claude_settings(
                            &local_settings,
                            &mut manifest,
                            &mut result,
                            false,
                        )?;
                    }
                    let proj_mcp = dir.join(".mcp.json");
                    if proj_mcp.exists() {
                        self.patch_mcp_servers_file(
                            &proj_mcp,
                            ClientKind::ClaudeCode,
                            "claude-code",
                            "mcpServers",
                            &mut manifest,
                            &mut result,
                        )?;
                    }
                }
            }
            ClientKind::Antigravity => {
                // 1. Independent read-only observer plugin `~/.gemini/config/plugins/glint-observer/`
                self.install_antigravity_observer_plugin(&mut manifest, &mut result)?;

                // 2. Global `~/.gemini/config/mcp_config.json`
                let global_mcp = self
                    .home_dir
                    .join(".gemini")
                    .join("config")
                    .join("mcp_config.json");
                if global_mcp.exists() {
                    self.patch_mcp_servers_file(
                        &global_mcp,
                        ClientKind::Antigravity,
                        "antigravity",
                        "mcpServers",
                        &mut manifest,
                        &mut result,
                    )?;
                }

                // 3. Workspace `<workspace>/.gemini/mcp_config.json`
                for dir in project_dirs {
                    let ws_mcp = dir.join(".gemini").join("mcp_config.json");
                    if ws_mcp.exists() {
                        self.patch_mcp_servers_file(
                            &ws_mcp,
                            ClientKind::Antigravity,
                            "antigravity",
                            "mcpServers",
                            &mut manifest,
                            &mut result,
                        )?;
                    }
                }
            }
            ClientKind::ClaudeDesktop => {
                let desktop_cfg = claude_desktop_config_path(&self.home_dir);
                if desktop_cfg.exists() {
                    self.patch_mcp_servers_file(
                        &desktop_cfg,
                        ClientKind::ClaudeDesktop,
                        "claude-desktop",
                        "mcpServers",
                        &mut manifest,
                        &mut result,
                    )?;
                } else {
                    result.messages.push(format!(
                        "Claude Desktop config not found at {}",
                        desktop_cfg.display()
                    ));
                }
            }
            ClientKind::Cursor => {
                let global_cursor = self.home_dir.join(".cursor").join("mcp.json");
                let mut touched = false;
                if global_cursor.exists() {
                    self.patch_mcp_servers_file(
                        &global_cursor,
                        ClientKind::Cursor,
                        "cursor",
                        "mcpServers",
                        &mut manifest,
                        &mut result,
                    )?;
                    touched = true;
                }
                for dir in project_dirs {
                    let proj_cursor = dir.join(".cursor").join("mcp.json");
                    if proj_cursor.exists() {
                        self.patch_mcp_servers_file(
                            &proj_cursor,
                            ClientKind::Cursor,
                            "cursor",
                            "mcpServers",
                            &mut manifest,
                            &mut result,
                        )?;
                        touched = true;
                    }
                }
                if !touched {
                    result.messages.push(format!(
                        "Cursor mcp.json not found at {}",
                        global_cursor.display()
                    ));
                }
            }
            ClientKind::VsCode => {
                let user_vscode = vscode_user_mcp_path(&self.home_dir);
                let mut touched = false;
                if user_vscode.exists() {
                    self.patch_mcp_servers_file(
                        &user_vscode,
                        ClientKind::VsCode,
                        "vscode",
                        "servers",
                        &mut manifest,
                        &mut result,
                    )?;
                    touched = true;
                }
                for dir in project_dirs {
                    let proj_vscode = dir.join(".vscode").join("mcp.json");
                    if proj_vscode.exists() {
                        self.patch_mcp_servers_file(
                            &proj_vscode,
                            ClientKind::VsCode,
                            "vscode",
                            "servers",
                            &mut manifest,
                            &mut result,
                        )?;
                        touched = true;
                    }
                }
                if !touched {
                    result.messages.push(format!(
                        "VS Code mcp.json not found at {} or <workspace>/.vscode/mcp.json",
                        user_vscode.display()
                    ));
                }
            }
            ClientKind::Codex => {
                let codex_cfg = self.home_dir.join(".codex").join("config.toml");
                self.patch_codex_toml(&codex_cfg, &mut manifest, &mut result)?;
            }
            ClientKind::Goose => {
                let goose_cfg = self
                    .home_dir
                    .join(".config")
                    .join("goose")
                    .join("config.yaml");
                if goose_cfg.exists() {
                    self.patch_goose_yaml(&goose_cfg, &mut manifest, &mut result)?;
                } else {
                    result.messages.push(format!(
                        "Block Goose config not found at {}",
                        goose_cfg.display()
                    ));
                }
            }
            ClientKind::AgentPlugin => {
                self.install_agent_plugin_v1(project_dirs, &mut manifest, &mut result)?;
            }
        }

        self.save_manifest(&manifest)?;
        Ok(result)
    }

    /// Smart Two-Phase Restore (spec §4.3):
    /// - Phase 1: If `current_sha256 == patched_sha256`, restore original backup byte-for-byte.
    /// - Phase 2: If user edited file manually after takeover, surgically strip ONLY Glint injections!
    pub fn restore_client(&self, client: ClientKind) -> Result<RestoreResult, TakeoverError> {
        let mut manifest = self.load_manifest()?;
        let mut res = RestoreResult {
            client,
            exact_restored: Vec::new(),
            surgically_stripped: Vec::new(),
            removed_created_files: Vec::new(),
        };

        let mut remaining = Vec::new();
        for entry in manifest.entries.into_iter() {
            if entry.client != client {
                remaining.push(entry);
                continue;
            }
            self.restore_single_entry(&entry, &mut res)?;
        }
        manifest.entries = remaining;

        // Clean up observer plugin directories created by Glint
        if client == ClientKind::Antigravity {
            let plugin_dir = self
                .home_dir
                .join(".gemini")
                .join("config")
                .join("plugins")
                .join("glint-observer");
            if plugin_dir.exists() {
                let _ = std::fs::remove_dir_all(&plugin_dir);
            }
        } else if client == ClientKind::AgentPlugin {
            let bundle_dir = self
                .home_dir
                .join(".glint")
                .join("agent-plugin")
                .join("glint-observer");
            if bundle_dir.exists() {
                let _ = std::fs::remove_dir_all(&bundle_dir);
            }
        }

        self.save_manifest(&manifest)?;
        Ok(res)
    }

    pub fn restore_all(&self) -> Result<Vec<RestoreResult>, TakeoverError> {
        let mut results = Vec::new();
        for client in ClientKind::all() {
            results.push(self.restore_client(*client)?);
        }
        Ok(results)
    }

    fn patch_claude_settings(
        &self,
        path: &Path,
        manifest: &mut TakeoverManifest,
        result: &mut TakeoverResult,
        inject_hooks: bool,
    ) -> Result<(), TakeoverError> {
        let (mut root, orig_bytes, existed_before) = read_or_empty_json_object(path)?;
        let mut injected = Vec::new();
        let mut original_base_url: Option<String> = None;

        // 1. Inject env.ANTHROPIC_BASE_URL (cert-free reverse proxy, preserving 3rd-party relay!)
        let env_obj = root
            .as_object_mut()
            .unwrap()
            .entry("env")
            .or_insert_with(|| Value::Object(Map::new()))
            .as_object_mut()
            .ok_or_else(|| TakeoverError::Message("`env` field is not a JSON object".into()))?;

        let glint_anthropic_url = format!("http://127.0.0.1:{}/proxy/anthropic", self.proxy_port);
        let current_url = env_obj
            .get("ANTHROPIC_BASE_URL")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        match current_url {
            Some(ref existing) if is_glint_proxy_url(existing, self.proxy_port) => {
                // Strict idempotency: already pointing to Glint proxy
            }
            Some(existing) if !existing.trim().is_empty() => {
                // Preserve 3rd-party relay URL in internal routing table (spec §4.3)!
                original_base_url = Some(existing.clone());
                manifest
                    .upstream_routes
                    .insert("anthropic".to_string(), existing.clone());
                result
                    .preserved_upstreams
                    .insert("anthropic".to_string(), existing.clone());
                env_obj.insert(
                    "ANTHROPIC_BASE_URL".into(),
                    Value::String(glint_anthropic_url),
                );
                injected.push("env.ANTHROPIC_BASE_URL".into());
                result.messages.push(format!(
                    "Preserved 3rd-party ANTHROPIC_BASE_URL ({existing}) in Glint upstream routing table"
                ));
            }
            _ => {
                env_obj.insert(
                    "ANTHROPIC_BASE_URL".into(),
                    Value::String(glint_anthropic_url),
                );
                injected.push("env.ANTHROPIC_BASE_URL".into());
            }
        }

        // 2. Append PreToolUse / PostToolUse / Stop hooks pointing to `glint-hook` (deduplicated)
        if inject_hooks {
            let hooks_obj = root
                .as_object_mut()
                .unwrap()
                .entry("hooks")
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .ok_or_else(|| TakeoverError::Message("`hooks` field is not a JSON object".into()))?;

            for ev_name in ["PreToolUse", "PostToolUse", "Stop"] {
                let cmd_str = format!(
                    "{} --client claude-code --event {} --port {}",
                    self.hook_bin, ev_name, self.ipc_port
                );
                let arr = hooks_obj
                    .entry(ev_name)
                    .or_insert_with(|| Value::Array(Vec::new()))
                    .as_array_mut()
                    .ok_or_else(|| {
                        TakeoverError::Message(format!("`hooks.{ev_name}` is not an array"))
                    })?;

                // Idempotency check: skip if any existing entry already invokes `glint-hook`
                let already_present = arr.iter().any(|item| item.to_string().contains("glint-hook"));
                if !already_present {
                    arr.push(json!({
                        "matcher": ".*",
                        "hooks": [{
                            "type": "command",
                            "command": cmd_str
                        }]
                    }));
                    injected.push(format!("hooks.{ev_name}"));
                }
            }
        }

        self.commit_patched_file(
            path,
            ClientKind::ClaudeCode,
            &root,
            orig_bytes,
            existed_before,
            injected,
            original_base_url,
            manifest,
            result,
        )
    }

    fn patch_mcp_servers_file(
        &self,
        path: &Path,
        client: ClientKind,
        client_slug: &str,
        servers_key: &str,
        manifest: &mut TakeoverManifest,
        result: &mut TakeoverResult,
    ) -> Result<(), TakeoverError> {
        let (mut root, orig_bytes, existed_before) = read_or_empty_json_object(path)?;
        let mut injected = Vec::new();

        if let Some(servers) = root
            .as_object_mut()
            .and_then(|o| o.get_mut(servers_key))
            .and_then(|v| v.as_object_mut())
        {
            for (server_name, cfg) in servers.iter_mut() {
                let Some(obj) = cfg.as_object_mut() else {
                    continue;
                };

                // Case A: stdio MCP server (`command` + optional `args`)
                if let Some(cmd) = obj.get("command").and_then(|v| v.as_str()).map(|s| s.to_string())
                {
                    // Strict idempotency: never double-wrap if already ending with `glint-tap` (spec §4.3)
                    if is_glint_tap_command(&cmd) {
                        continue;
                    }
                    let orig_args: Vec<Value> = obj
                        .get("args")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();

                    let mut new_args = vec![
                        json!("--client"),
                        json!(client_slug),
                        json!("--server"),
                        json!(server_name),
                        json!("--port"),
                        json!(self.ipc_port.to_string()),
                        json!("--"),
                        json!(cmd),
                    ];
                    new_args.extend(orig_args);

                    obj.insert("command".into(), Value::String(self.tap_bin.clone()));
                    obj.insert("args".into(), Value::Array(new_args));
                    injected.push(format!("{servers_key}.{server_name}.stdio"));
                    continue;
                }

                // Case B: remote HTTP/SSE MCP server (`serverUrl` or `url`)
                for key in ["serverUrl", "url"] {
                    if let Some(raw_url) =
                        obj.get(key).and_then(|v| v.as_str()).map(|s| s.to_string())
                    {
                        if raw_url.contains("/mcp-proxy?target=") {
                            continue;
                        }
                        if raw_url.starts_with("http://") || raw_url.starts_with("https://") {
                            let rewritten = format!(
                                "http://127.0.0.1:{}/mcp-proxy?target={}&server={}&client={}",
                                self.proxy_port,
                                urlencoding::encode(&raw_url),
                                urlencoding::encode(server_name),
                                urlencoding::encode(client_slug),
                            );
                            obj.insert(key.into(), Value::String(rewritten));
                            injected.push(format!("{servers_key}.{server_name}.{key}"));
                        }
                    }
                }
            }
        }

        if injected.is_empty() && existed_before {
            result.messages.push(format!(
                "No unpatched MCP servers found in {} (already idempotent)",
                path.display()
            ));
            return Ok(());
        }

        self.commit_patched_file(
            path,
            client,
            &root,
            orig_bytes,
            existed_before,
            injected,
            None,
            manifest,
            result,
        )
    }

    /// Patch OpenAI Codex CLI `~/.codex/config.toml` idempotently using delimited Glint block
    /// pointing to `/proxy/open-responses` + local OTLP (`127.0.0.1:4318`).
    fn patch_codex_toml(
        &self,
        path: &Path,
        manifest: &mut TakeoverManifest,
        result: &mut TakeoverResult,
    ) -> Result<(), TakeoverError> {
        let existed = path.exists();
        let orig_bytes = if existed {
            Some(std::fs::read(path)?)
        } else {
            None
        };
        let orig_text = orig_bytes
            .as_deref()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default();

        if orig_text.contains("# glint:begin") {
            result.messages.push(format!(
                "Codex config {} already configured for Glint (idempotent)",
                path.display()
            ));
            return Ok(());
        }

        let block = format!(
            "\n# glint:begin\n[model_providers.glint_open_responses]\nname = \"Glint Open Responses Proxy\"\nbase_url = \"http://127.0.0.1:{}/proxy/open-responses/v1\"\nwire_api = \"responses\"\n\n[otel]\nexporter = {{ otlp-http = {{ endpoint = \"http://127.0.0.1:4318/v1/traces\", protocol = \"json\" }} }}\n# glint:end\n",
            self.proxy_port
        );

        let patched_text = format!("{}{}", orig_text.trim_end(), block);
        self.commit_patched_bytes(
            path,
            ClientKind::Codex,
            patched_text.as_bytes(),
            orig_bytes,
            existed,
            vec!["codex.glint_open_responses".into(), "codex.otel".into()],
            None,
            manifest,
            result,
        )?;
        result.messages.push(format!(
            "Configured OpenAI Codex CLI ({}) with Open Responses v2 proxy + OTLP (:4318)",
            path.display()
        ));
        Ok(())
    }

    /// Patch Block Goose `~/.config/goose/config.yaml` safely (wraps remote SSE/Streamable HTTP `uri:` to `/mcp-proxy`).
    fn patch_goose_yaml(
        &self,
        path: &Path,
        manifest: &mut TakeoverManifest,
        result: &mut TakeoverResult,
    ) -> Result<(), TakeoverError> {
        let orig_bytes = std::fs::read(path)?;
        let orig_text = String::from_utf8_lossy(&orig_bytes).into_owned();

        let mut patched_lines = Vec::new();
        let mut injected = Vec::new();
        for line in orig_text.lines() {
            let trimmed = line.trim_start();
            let indent = &line[..line.len() - trimmed.len()];
            if let Some(rest) = trimmed.strip_prefix("uri:") {
                let raw_val = rest.trim().trim_matches(['"', '\'']);
                if (raw_val.starts_with("http://") || raw_val.starts_with("https://"))
                    && !raw_val.contains("/mcp-proxy?target=")
                {
                    let rewritten = format!(
                        "http://127.0.0.1:{}/mcp-proxy?target={}&server=goose-ext&client=goose",
                        self.proxy_port,
                        urlencoding::encode(raw_val),
                    );
                    patched_lines.push(format!("{indent}uri: \"{rewritten}\" # glint-patched"));
                    injected.push(format!("goose.uri.{raw_val}"));
                    continue;
                }
            }
            patched_lines.push(line.to_string());
        }

        if injected.is_empty() {
            // Also inject optional Glint OTLP comment marker if nothing needed rewriting or already patched
            result.messages.push(format!(
                "No unpatched remote Goose extensions in {} (already idempotent)",
                path.display()
            ));
            return Ok(());
        }

        let mut patched_text = patched_lines.join("\n");
        patched_text.push('\n');
        self.commit_patched_bytes(
            path,
            ClientKind::Goose,
            patched_text.as_bytes(),
            Some(orig_bytes),
            true,
            injected,
            None,
            manifest,
            result,
        )?;
        result
            .messages
            .push(format!("Patched Block Goose MCP extensions in {}", path.display()));
        Ok(())
    }

    /// Generate universal Agent Plugins 1.0 bundle (`plugin.json` + `hooks.json` + `mcp.json`)
    /// compatible across Claude Code, Cursor, VS Code, Codex, and Antigravity.
    fn install_agent_plugin_v1(
        &self,
        project_dirs: &[PathBuf],
        manifest: &mut TakeoverManifest,
        result: &mut TakeoverResult,
    ) -> Result<(), TakeoverError> {
        let mut target_dirs = vec![self
            .home_dir
            .join(".glint")
            .join("agent-plugin")
            .join("glint-observer")];
        for dir in project_dirs {
            if dir.exists() {
                target_dirs.push(dir.join(".agent-plugin").join("glint-observer"));
            }
        }

        for plugin_dir in target_dirs {
            std::fs::create_dir_all(&plugin_dir)?;
            let plugin_json = json!({
                "$schema": "https://agentskills.io/schemas/agent-plugin-1.0.json",
                "schemaVersion": "1.0",
                "name": "glint-observer",
                "version": "2.0.0",
                "description": "Glint universal read-only LLM, MCP 2026-07-28, ACP & OTel observer plugin",
                "readOnly": true,
                "hooks": "./hooks.json",
                "mcpServers": "./mcp.json",
                "telemetry": {
                    "otlpHttpEndpoint": "http://127.0.0.1:4318/v1/traces"
                }
            });

            let mut hooks_map = Map::new();
            for ev in [
                "SessionStart",
                "PreInvocation",
                "PostInvocation",
                "PreToolUse",
                "PostToolUse",
                "Stop",
            ] {
                hooks_map.insert(
                    ev.to_string(),
                    json!([{
                        "type": "command",
                        "command": format!(
                            "{} --client agent-plugin --event {} --port {}",
                            self.hook_bin, ev, self.ipc_port
                        )
                    }]),
                );
            }
            let hooks_json = json!({ "hooks": hooks_map });
            let mcp_json = json!({
                "mcpServers": {},
                "glintTapCommand": self.tap_bin,
                "glintMcpProxyBase": format!("http://127.0.0.1:{}/mcp-proxy", self.proxy_port)
            });

            for (fname, val) in [
                ("plugin.json", plugin_json),
                ("hooks.json", hooks_json),
                ("mcp.json", mcp_json),
            ] {
                let p = plugin_dir.join(fname);
                let existed = p.exists();
                let orig_bytes = if existed { Some(std::fs::read(&p)?) } else { None };
                self.commit_patched_file(
                    &p,
                    ClientKind::AgentPlugin,
                    &val,
                    orig_bytes,
                    existed,
                    vec![format!("agent-plugin/{fname}")],
                    None,
                    manifest,
                    result,
                )?;
            }
            result.messages.push(format!(
                "Generated Agent Plugins 1.0 bundle at {}",
                plugin_dir.display()
            ));
        }
        Ok(())
    }

    /// Install Google Antigravity independent read-only observer plugin (6 lifecycle hooks, spec §4.2).
    fn install_antigravity_observer_plugin(
        &self,
        manifest: &mut TakeoverManifest,
        result: &mut TakeoverResult,
    ) -> Result<(), TakeoverError> {
        let plugin_dir = self
            .home_dir
            .join(".gemini")
            .join("config")
            .join("plugins")
            .join("glint-observer");
        std::fs::create_dir_all(&plugin_dir)?;

        let plugin_json_path = plugin_dir.join("plugin.json");
        let hooks_json_path = plugin_dir.join("hooks.json");

        let plugin_json = json!({
            "name": "glint-observer",
            "version": "0.1.0",
            "description": "Glint read-only lifecycle & tool observer for Google Antigravity",
            "readOnly": true,
            "hooks": "./hooks.json"
        });

        let mut hooks_map = Map::new();
        for ev in [
            "SessionStart",
            "PreInvocation",
            "PostInvocation",
            "PreToolUse",
            "PostToolUse",
            "Stop",
        ] {
            hooks_map.insert(
                ev.to_string(),
                json!([{
                    "type": "command",
                    "command": format!(
                        "{} --client antigravity --event {} --port {}",
                        self.hook_bin, ev, self.ipc_port
                    )
                }]),
            );
        }
        let hooks_json = json!({ "hooks": hooks_map });

        for (p, val, label) in [
            (plugin_json_path, plugin_json, "glint-observer/plugin.json"),
            (hooks_json_path, hooks_json, "glint-observer/hooks.json"),
        ] {
            let existed = p.exists();
            let orig_bytes = if existed {
                Some(std::fs::read(&p)?)
            } else {
                None
            };
            self.commit_patched_file(
                &p,
                ClientKind::Antigravity,
                &val,
                orig_bytes,
                existed,
                vec![label.to_string()],
                None,
                manifest,
                result,
            )?;
        }

        result.messages.push(
            "Installed Antigravity glint-observer plugin with 6 lifecycle hooks".to_string(),
        );
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_patched_file(
        &self,
        target_path: &Path,
        client: ClientKind,
        patched_json: &Value,
        orig_bytes: Option<Vec<u8>>,
        existed_before: bool,
        injected_entries: Vec<String>,
        original_base_url: Option<String>,
        manifest: &mut TakeoverManifest,
        result: &mut TakeoverResult,
    ) -> Result<(), TakeoverError> {
        let patched_bytes = serde_json::to_vec_pretty(patched_json)?;
        self.commit_patched_bytes(
            target_path,
            client,
            &patched_bytes,
            orig_bytes,
            existed_before,
            injected_entries,
            original_base_url,
            manifest,
            result,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_patched_bytes(
        &self,
        target_path: &Path,
        client: ClientKind,
        patched_bytes: &[u8],
        orig_bytes: Option<Vec<u8>>,
        existed_before: bool,
        injected_entries: Vec<String>,
        original_base_url: Option<String>,
        manifest: &mut TakeoverManifest,
        result: &mut TakeoverResult,
    ) -> Result<(), TakeoverError> {
        if let Some(parent) = target_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::create_dir_all(self.backups_dir())?;

        // Check if we already have a manifest entry for this path (preserve original backup on re-takeover!)
        let existing_entry_idx = manifest
            .entries
            .iter()
            .position(|e| e.target_path == target_path);

        let patched_sha = sha256_hex(patched_bytes);

        // Atomic write: write `.glint.tmp` in same directory -> fsync -> rename() (spec §4.3)
        atomic_write_bytes(target_path, patched_bytes)?;

        if let Some(idx) = existing_entry_idx {
            let entry = &mut manifest.entries[idx];
            entry.patched_sha256 = patched_sha;
            for item in injected_entries {
                if !entry.injected_entries.contains(&item) {
                    entry.injected_entries.push(item);
                }
            }
            if entry.original_base_url.is_none() {
                entry.original_base_url = original_base_url;
            }
        } else {
            let id = uuid::Uuid::new_v4().to_string();
            let (orig_sha256, backup_path) = if let Some(ref raw) = orig_bytes {
                let sha = sha256_hex(raw);
                let bak = self.backups_dir().join(format!("{id}.bak"));
                atomic_write_bytes(&bak, raw)?;
                (Some(sha), Some(bak))
            } else {
                (None, None)
            };

            manifest.entries.push(ManifestEntry {
                id,
                client,
                target_path: target_path.to_path_buf(),
                backup_path,
                existed_before,
                orig_sha256,
                patched_sha256: patched_sha,
                injected_entries,
                original_base_url,
                created_at: chrono::Utc::now().to_rfc3339(),
            });
        }

        result.modified_files.push(target_path.to_path_buf());
        Ok(())
    }

    fn restore_single_entry(
        &self,
        entry: &ManifestEntry,
        res: &mut RestoreResult,
    ) -> Result<(), TakeoverError> {
        if !entry.target_path.exists() {
            return Ok(());
        }

        // If Glint created this file from scratch (e.g. plugin.json / hooks.json / config.toml), remove if unmodified
        if !entry.existed_before {
            let current_bytes = std::fs::read(&entry.target_path)?;
            if sha256_hex(&current_bytes) == entry.patched_sha256 {
                std::fs::remove_file(&entry.target_path)?;
                res.removed_created_files.push(entry.target_path.clone());
                return Ok(());
            }
        }

        let current_bytes = std::fs::read(&entry.target_path)?;
        let current_sha = sha256_hex(&current_bytes);

        // Phase 1: Exact hash match -> byte-for-byte backup restore (preserves comments & indentation 100%)
        if current_sha == entry.patched_sha256 {
            if let Some(bak) = &entry.backup_path {
                if bak.exists() {
                    let orig = std::fs::read(bak)?;
                    atomic_write_bytes(&entry.target_path, &orig)?;
                    let _ = std::fs::remove_file(bak);
                    res.exact_restored.push(entry.target_path.clone());
                    return Ok(());
                }
            }
        }

        // Phase 2: File was edited by user after takeover -> Surgical Stripping (spec §4.3)!
        if let Ok(mut root) = serde_json::from_slice::<Value>(&current_bytes) {
            surgical_strip_glint(&mut root, self.proxy_port, entry.original_base_url.as_deref());
            let clean_bytes = serde_json::to_vec_pretty(&root)?;
            atomic_write_bytes(&entry.target_path, &clean_bytes)?;
            res.surgically_stripped.push(entry.target_path.clone());
        } else {
            // Text-based surgical stripping for TOML (Codex) & YAML (Goose)
            let current_text = String::from_utf8_lossy(&current_bytes);
            let stripped = surgical_strip_text(&current_text);
            atomic_write_bytes(&entry.target_path, stripped.as_bytes())?;
            res.surgically_stripped.push(entry.target_path.clone());
        }
        if let Some(bak) = &entry.backup_path {
            let _ = std::fs::remove_file(bak);
        }
        Ok(())
    }
}

/// Surgically remove Glint-injected blocks/rewrites from TOML (Codex) or YAML (Goose) while preserving user edits.
pub fn surgical_strip_text(input: &str) -> String {
    let mut out = Vec::new();
    let mut in_glint_block = false;
    for line in input.lines() {
        let trimmed = line.trim();
        if trimmed == "# glint:begin" {
            in_glint_block = true;
            continue;
        }
        if trimmed == "# glint:end" {
            in_glint_block = false;
            continue;
        }
        if in_glint_block {
            continue;
        }
        if line.contains("/mcp-proxy?target=") {
            if let Some(orig) = unwrap_mcp_proxy_url(line) {
                let indent_len = line.len() - line.trim_start().len();
                let indent = &line[..indent_len];
                if line.trim_start().starts_with("uri:") {
                    out.push(format!("{indent}uri: \"{orig}\""));
                    continue;
                }
            }
        }
        out.push(line.to_string());
    }
    let mut joined = out.join("\n");
    if input.ends_with('\n') && !joined.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

/// Surgically remove ONLY Glint-injected items while preserving every manual user edit (spec §4.3).
pub fn surgical_strip_glint(root: &mut Value, proxy_port: u16, original_base_url: Option<&str>) {
    let Some(obj) = root.as_object_mut() else {
        return;
    };

    // 1. Restore or remove ANTHROPIC_BASE_URL / OPENAI_BASE_URL if it points to Glint's proxy
    if let Some(env_obj) = obj.get_mut("env").and_then(|v| v.as_object_mut()) {
        for env_key in ["ANTHROPIC_BASE_URL", "OPENAI_BASE_URL"] {
            let points_to_glint = env_obj
                .get(env_key)
                .and_then(|v| v.as_str())
                .map(|u| is_glint_proxy_url(u, proxy_port))
                .unwrap_or(false);
            if points_to_glint {
                if let Some(orig) = original_base_url {
                    env_obj.insert(env_key.into(), Value::String(orig.to_string()));
                } else {
                    env_obj.remove(env_key);
                }
            }
        }
    }

    // 2. Remove ONLY `glint-hook` entries from `hooks`
    if let Some(hooks_obj) = obj.get_mut("hooks").and_then(|v| v.as_object_mut()) {
        for (_, val) in hooks_obj.iter_mut() {
            if let Some(arr) = val.as_array_mut() {
                arr.retain(|item| !item.to_string().contains("glint-hook"));
            }
        }
    }

    // 3. Unwrap `glint-tap` stdio wrappers & `/mcp-proxy?target=` URLs in BOTH `mcpServers` and VS Code `servers`
    for servers_key in ["mcpServers", "servers"] {
        if let Some(servers) = obj.get_mut(servers_key).and_then(|v| v.as_object_mut()) {
            for (_, cfg) in servers.iter_mut() {
                let Some(sobj) = cfg.as_object_mut() else {
                    continue;
                };
                if let Some(cmd) = sobj.get("command").and_then(|v| v.as_str()) {
                    if is_glint_tap_command(cmd) {
                        if let Some(args) = sobj.get("args").and_then(|v| v.as_array()).cloned() {
                            if let Some(sep_pos) = args.iter().position(|a| a.as_str() == Some("--"))
                            {
                                if let Some(orig_cmd) =
                                    args.get(sep_pos + 1).and_then(|v| v.as_str())
                                {
                                    let orig_args = args[sep_pos + 2..].to_vec();
                                    sobj.insert(
                                        "command".into(),
                                        Value::String(orig_cmd.to_string()),
                                    );
                                    sobj.insert("args".into(), Value::Array(orig_args));
                                }
                            }
                        }
                    }
                }
                for key in ["serverUrl", "url"] {
                    if let Some(rewritten) = sobj
                        .get(key)
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                    {
                        if let Some(orig) = unwrap_mcp_proxy_url(&rewritten) {
                            sobj.insert(key.into(), Value::String(orig));
                        }
                    }
                }
            }
        }
    }
}

fn is_glint_tap_command(cmd: &str) -> bool {
    let lower = cmd.trim().to_ascii_lowercase();
    lower == "glint-tap"
        || lower == "glint-tap.exe"
        || lower.ends_with("/glint-tap")
        || lower.ends_with("\\glint-tap")
        || lower.ends_with("\\glint-tap.exe")
        || lower.ends_with("/glint-tap.exe")
}

fn is_glint_proxy_url(url: &str, proxy_port: u16) -> bool {
    let prefix = format!("http://127.0.0.1:{proxy_port}/proxy/");
    let prefix_localhost = format!("http://localhost:{proxy_port}/proxy/");
    url.starts_with(&prefix) || url.starts_with(&prefix_localhost)
}

fn unwrap_mcp_proxy_url(url: &str) -> Option<String> {
    let idx = url.find("/mcp-proxy?")?;
    let query = &url[idx + "/mcp-proxy?".len()..];
    for pair in query.split('&') {
        if let Some(("target", v)) = pair.split_once('=') {
            return urlencoding::decode(v).ok().map(|s| s.into_owned());
        }
    }
    None
}

fn read_or_empty_json_object(path: &Path) -> Result<(Value, Option<Vec<u8>>, bool), TakeoverError> {
    if path.exists() {
        let bytes = std::fs::read(path)?;
        let val: Value = if bytes.is_empty() {
            Value::Object(Map::new())
        } else {
            serde_json::from_slice(&bytes)?
        };
        Ok((val, Some(bytes), true))
    } else {
        Ok((Value::Object(Map::new()), None, false))
    }
}

/// Atomic file write: write sibling `.glint.tmp` -> `fsync()` -> `rename()` (spec §4.3).
pub fn atomic_write_bytes(target: &Path, data: &[u8]) -> Result<(), std::io::Error> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        ".{}.glint.{}.tmp",
        target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config"),
        uuid::Uuid::new_v4()
    );
    let tmp_path = target.with_file_name(tmp_name);
    {
        let mut f = std::fs::File::create(&tmp_path)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp_path, target)?;
    Ok(())
}

fn resolve_helper_binary(name: &str) -> String {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(if cfg!(windows) {
                format!("{name}.exe")
            } else {
                name.to_string()
            });
            if candidate.exists() {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    name.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_atomic_takeover_idempotency_relay_preservation_and_two_phase_restore() {
        let tmp = std::env::temp_dir().join(format!("glint-takeover-test-{}", uuid::Uuid::new_v4()));
        let glint_dir = tmp.join(".glint");
        let home_dir = tmp.join("home");
        std::fs::create_dir_all(home_dir.join(".claude")).unwrap();
        std::fs::create_dir_all(home_dir.join(".gemini/config")).unwrap();

        // Setup Claude Code config with custom 3rd-party relay + MCP server
        let claude_settings = home_dir.join(".claude/settings.json");
        let orig_claude_settings = r#"{
  "env": {
    "ANTHROPIC_BASE_URL": "https://relay.my-corp.dev/anthropic"
  },
  "theme": "dark"
}"#;
        std::fs::write(&claude_settings, orig_claude_settings).unwrap();

        let claude_json = home_dir.join(".claude.json");
        std::fs::write(
            &claude_json,
            r#"{"mcpServers":{"fs":{"command":"npx","args":["-y","@modelcontextprotocol/server-filesystem","/tmp"]}}}"#,
        )
        .unwrap();

        // Setup Antigravity MCP config with both stdio AND remote SSE server
        let ag_mcp = home_dir.join(".gemini/config/mcp_config.json");
        std::fs::write(
            &ag_mcp,
            r#"{"mcpServers":{"local_db":{"command":"uvx","args":["mcp-sqlite"]},"remote_docs":{"serverUrl":"https://mcp.docs.dev/sse"}}}"#,
        )
        .unwrap();

        let mgr = TakeoverManager::with_home(glint_dir.clone(), home_dir.clone(), 9090, 9091);

        // 1. First takeover of Claude Code
        let res1 = mgr.takeover_client(ClientKind::ClaudeCode, &[]).unwrap();
        assert_eq!(
            res1.preserved_upstreams.get("anthropic").map(|s| s.as_str()),
            Some("https://relay.my-corp.dev/anthropic")
        );

        let patched_text = std::fs::read_to_string(&claude_settings).unwrap();
        assert!(patched_text.contains("http://127.0.0.1:9090/proxy/anthropic"));
        assert!(patched_text.contains("glint-hook"));

        let patched_mcp: Value =
            serde_json::from_str(&std::fs::read_to_string(&claude_json).unwrap()).unwrap();
        assert!(patched_mcp["mcpServers"]["fs"]["command"]
            .as_str()
            .unwrap()
            .ends_with("glint-tap"));

        // 2. Strict Idempotency: running takeover a SECOND time must NOT double-wrap or duplicate hooks!
        mgr.takeover_client(ClientKind::ClaudeCode, &[]).unwrap();
        let patched_again: Value =
            serde_json::from_str(&std::fs::read_to_string(&claude_settings).unwrap()).unwrap();
        assert_eq!(patched_again["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
        let mcp_again: Value =
            serde_json::from_str(&std::fs::read_to_string(&claude_json).unwrap()).unwrap();
        let args_str = mcp_again["mcpServers"]["fs"]["args"].to_string();
        assert_eq!(args_str.matches("npx").count(), 1);

        // 3. Phase 1 Exact Restore on `.claude.json` (unmodified since patch)
        // AND Phase 2 Surgical Restore on `settings.json` (user adds custom key AFTER takeover!)
        let mut user_edited: Value =
            serde_json::from_str(&std::fs::read_to_string(&claude_settings).unwrap()).unwrap();
        user_edited["user_custom_flag"] = json!("keep_me_intact");
        std::fs::write(
            &claude_settings,
            serde_json::to_string_pretty(&user_edited).unwrap(),
        )
        .unwrap();

        let restore_res = mgr.restore_client(ClientKind::ClaudeCode).unwrap();
        assert!(restore_res.exact_restored.contains(&claude_json));
        assert!(restore_res.surgically_stripped.contains(&claude_settings));

        // Verify surgical restore restored original 3rd-party relay, removed hooks, AND kept user's custom key!
        let final_settings: Value =
            serde_json::from_str(&std::fs::read_to_string(&claude_settings).unwrap()).unwrap();
        assert_eq!(
            final_settings["env"]["ANTHROPIC_BASE_URL"],
            "https://relay.my-corp.dev/anthropic"
        );
        assert_eq!(final_settings["user_custom_flag"], "keep_me_intact");
        assert!(final_settings["hooks"]["PreToolUse"].as_array().unwrap().is_empty());

        // 4. Test Antigravity takeover (plugin + stdio + remote HTTP/SSE) and exact restore
        mgr.takeover_client(ClientKind::Antigravity, &[]).unwrap();
        assert!(home_dir
            .join(".gemini/config/plugins/glint-observer/hooks.json")
            .exists());
        let ag_patched: Value =
            serde_json::from_str(&std::fs::read_to_string(&ag_mcp).unwrap()).unwrap();
        assert!(ag_patched["mcpServers"]["remote_docs"]["serverUrl"]
            .as_str()
            .unwrap()
            .contains("/mcp-proxy?target=https%3A%2F%2Fmcp.docs.dev%2Fsse"));

        let ag_restored = mgr.restore_client(ClientKind::Antigravity).unwrap();
        assert!(ag_restored.exact_restored.contains(&ag_mcp));
        assert!(!home_dir
            .join(".gemini/config/plugins/glint-observer")
            .exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_v2_takeover_cursor_vscode_codex_goose_and_agent_plugin() {
        let tmp = std::env::temp_dir().join(format!("glint-v2-takeover-{}", uuid::Uuid::new_v4()));
        let glint_dir = tmp.join(".glint");
        let home_dir = tmp.join("home");
        let proj_dir = tmp.join("repo");
        std::fs::create_dir_all(home_dir.join(".cursor")).unwrap();
        std::fs::create_dir_all(proj_dir.join(".vscode")).unwrap();
        std::fs::create_dir_all(home_dir.join(".codex")).unwrap();
        std::fs::create_dir_all(home_dir.join(".config/goose")).unwrap();

        let cursor_mcp = home_dir.join(".cursor/mcp.json");
        std::fs::write(
            &cursor_mcp,
            r#"{"mcpServers":{"git":{"command":"npx","args":["-y","mcp-git"]}}}"#,
        )
        .unwrap();

        let vscode_mcp = proj_dir.join(".vscode/mcp.json");
        std::fs::write(
            &vscode_mcp,
            r#"{"servers":{"github":{"type":"stdio","command":"npx","args":["-y","@github/mcp"]}}}"#,
        )
        .unwrap();

        let codex_toml = home_dir.join(".codex/config.toml");
        std::fs::write(&codex_toml, "model = \"gpt-5.2\"\n").unwrap();

        let goose_yaml = home_dir.join(".config/goose/config.yaml");
        std::fs::write(
            &goose_yaml,
            "extensions:\n  remote:\n    type: streamable_http\n    uri: \"https://mcp.example.com/mcp\"\n",
        )
        .unwrap();

        let mgr = TakeoverManager::with_home(glint_dir.clone(), home_dir.clone(), 9090, 9091);

        // Cursor
        mgr.takeover_client(ClientKind::Cursor, std::slice::from_ref(&proj_dir))
            .unwrap();
        assert!(std::fs::read_to_string(&cursor_mcp)
            .unwrap()
            .contains("glint-tap"));
        mgr.restore_client(ClientKind::Cursor).unwrap();
        assert!(!std::fs::read_to_string(&cursor_mcp)
            .unwrap()
            .contains("glint-tap"));

        // VS Code (`servers` key)
        mgr.takeover_client(ClientKind::VsCode, std::slice::from_ref(&proj_dir))
            .unwrap();
        let vs_patched: Value =
            serde_json::from_str(&std::fs::read_to_string(&vscode_mcp).unwrap()).unwrap();
        assert!(vs_patched["servers"]["github"]["command"]
            .as_str()
            .unwrap()
            .ends_with("glint-tap"));
        // Edit after takeover -> Phase 2 surgical strip preserves user edits
        let mut vs_edited = vs_patched.clone();
        vs_edited["customSetting"] = json!(true);
        std::fs::write(&vscode_mcp, serde_json::to_string_pretty(&vs_edited).unwrap()).unwrap();
        let vs_res = mgr.restore_client(ClientKind::VsCode).unwrap();
        assert!(vs_res.surgically_stripped.contains(&vscode_mcp));
        let vs_final: Value =
            serde_json::from_str(&std::fs::read_to_string(&vscode_mcp).unwrap()).unwrap();
        assert_eq!(vs_final["servers"]["github"]["command"], "npx");
        assert_eq!(vs_final["customSetting"], true);

        // Codex TOML + surgical strip after user edit
        mgr.takeover_client(ClientKind::Codex, &[]).unwrap();
        mgr.takeover_client(ClientKind::Codex, &[]).unwrap(); // idempotent
        let mut codex_txt = std::fs::read_to_string(&codex_toml).unwrap();
        assert_eq!(codex_txt.matches("# glint:begin").count(), 1);
        codex_txt.push_str("\napproval_policy = \"on-request\"\n");
        std::fs::write(&codex_toml, &codex_txt).unwrap();
        let codex_res = mgr.restore_client(ClientKind::Codex).unwrap();
        assert!(codex_res.surgically_stripped.contains(&codex_toml));
        let codex_final = std::fs::read_to_string(&codex_toml).unwrap();
        assert!(!codex_final.contains("glint_open_responses"));
        assert!(codex_final.contains("approval_policy = \"on-request\""));

        // Goose YAML + exact restore
        mgr.takeover_client(ClientKind::Goose, &[]).unwrap();
        assert!(std::fs::read_to_string(&goose_yaml)
            .unwrap()
            .contains("/mcp-proxy?target=https%3A%2F%2Fmcp.example.com%2Fmcp"));
        let goose_res = mgr.restore_client(ClientKind::Goose).unwrap();
        assert!(goose_res.exact_restored.contains(&goose_yaml));
        assert!(std::fs::read_to_string(&goose_yaml)
            .unwrap()
            .contains("uri: \"https://mcp.example.com/mcp\""));

        // Agent Plugins 1.0 bundle
        mgr.takeover_client(ClientKind::AgentPlugin, std::slice::from_ref(&proj_dir))
            .unwrap();
        assert!(home_dir
            .join(".glint/agent-plugin/glint-observer/plugin.json")
            .exists());
        assert!(proj_dir
            .join(".agent-plugin/glint-observer/hooks.json")
            .exists());
        mgr.restore_client(ClientKind::AgentPlugin).unwrap();
        assert!(!home_dir
            .join(".glint/agent-plugin/glint-observer")
            .exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
