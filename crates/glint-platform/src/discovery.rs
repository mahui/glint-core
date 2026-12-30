use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClientKind {
    ClaudeCode,
    Antigravity,
    ClaudeDesktop,
    Cursor,
    #[serde(rename = "vscode", alias = "vs-code")]
    VsCode,
    Codex,
    Goose,
    AgentPlugin,
}

impl ClientKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ClientKind::ClaudeCode => "claude-code",
            ClientKind::Antigravity => "antigravity",
            ClientKind::ClaudeDesktop => "claude-desktop",
            ClientKind::Cursor => "cursor",
            ClientKind::VsCode => "vscode",
            ClientKind::Codex => "codex",
            ClientKind::Goose => "goose",
            ClientKind::AgentPlugin => "agent-plugin",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            ClientKind::ClaudeCode => "Claude Code",
            ClientKind::Antigravity => "Google Antigravity",
            ClientKind::ClaudeDesktop => "Claude Desktop",
            ClientKind::Cursor => "Cursor",
            ClientKind::VsCode => "VS Code / Copilot",
            ClientKind::Codex => "OpenAI Codex CLI",
            ClientKind::Goose => "Block Goose",
            ClientKind::AgentPlugin => "Agent Plugins 1.0 (Universal)",
        }
    }

    pub fn all() -> &'static [ClientKind] {
        &[
            ClientKind::ClaudeCode,
            ClientKind::Antigravity,
            ClientKind::ClaudeDesktop,
            ClientKind::Cursor,
            ClientKind::VsCode,
            ClientKind::Codex,
            ClientKind::Goose,
            ClientKind::AgentPlugin,
        ]
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredConfigFile {
    pub path: PathBuf,
    pub scope: String, // "global" | "project" | "plugin"
    pub exists: bool,
    pub is_taken_over: bool,
    pub mcp_server_count: usize,
    pub has_custom_base_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredClient {
    pub client: ClientKind,
    pub display_name: String,
    pub detected: bool,
    pub active_cwds: Vec<PathBuf>,
    pub config_files: Vec<DiscoveredConfigFile>,
    pub is_taken_over: bool,
    pub strategy_summary: String,
}

/// Inspect active OS processes to extract CWDs of running AI agents (Claude, Antigravity, Codex, Cursor, Goose).
pub fn discover_active_agent_cwds() -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_cwd(UpdateKind::Always),
    );

    let mut claude_cwds = HashSet::new();
    let mut antigravity_cwds = HashSet::new();

    for process in sys.processes().values() {
        let name = process.name().to_string_lossy().to_ascii_lowercase();
        let Some(cwd) = process.cwd() else {
            continue;
        };
        if !cwd.exists() {
            continue;
        }
        if name.contains("claude") || name.contains("codex") || name.contains("goose") {
            claude_cwds.insert(cwd.to_path_buf());
        } else if name.contains("antigravity") || name.contains("gemini") || name.contains("cursor")
        {
            antigravity_cwds.insert(cwd.to_path_buf());
        }
    }

    let mut c: Vec<PathBuf> = claude_cwds.into_iter().collect();
    let mut a: Vec<PathBuf> = antigravity_cwds.into_iter().collect();
    c.sort();
    a.sort();
    (c, a)
}

/// Discover all supported AI clients & their global/project configuration files (v2.0: 8 ecosystems).
pub fn discover_all_clients(
    home_override: Option<&Path>,
    extra_project_dirs: &[PathBuf],
    taken_over_paths: &HashSet<PathBuf>,
) -> Vec<DiscoveredClient> {
    let home = home_override.map(|p| p.to_path_buf()).unwrap_or_else(|| {
        directories::BaseDirs::new()
            .map(|d| d.home_dir().to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."))
    });

    let (mut claude_cwds, mut antigravity_cwds) = discover_active_agent_cwds();
    let mut all_cwds: Vec<PathBuf> = Vec::new();
    for dir in claude_cwds
        .iter()
        .chain(antigravity_cwds.iter())
        .chain(extra_project_dirs.iter())
    {
        if dir.exists() && !all_cwds.contains(dir) {
            all_cwds.push(dir.clone());
        }
    }
    for dir in extra_project_dirs {
        if dir.exists() {
            if !claude_cwds.contains(dir) {
                claude_cwds.push(dir.clone());
            }
            if !antigravity_cwds.contains(dir) {
                antigravity_cwds.push(dir.clone());
            }
        }
    }

    vec![
        discover_claude_code(&home, &claude_cwds, taken_over_paths),
        discover_antigravity(&home, &antigravity_cwds, taken_over_paths),
        discover_claude_desktop(&home, taken_over_paths),
        discover_cursor(&home, &all_cwds, taken_over_paths),
        discover_vscode(&home, &all_cwds, taken_over_paths),
        discover_codex(&home, taken_over_paths),
        discover_goose(&home, taken_over_paths),
        discover_agent_plugin(&home, &all_cwds, taken_over_paths),
    ]
}

fn discover_claude_code(
    home: &Path,
    cwds: &[PathBuf],
    taken_over: &HashSet<PathBuf>,
) -> DiscoveredClient {
    let mut files = vec![
        inspect_json_config(
            home.join(".claude").join("settings.json"),
            "global",
            taken_over,
        ),
        inspect_json_config(home.join(".claude.json"), "global", taken_over),
    ];

    for cwd in cwds {
        let local_settings = cwd.join(".claude").join("settings.local.json");
        let project_mcp = cwd.join(".mcp.json");
        if local_settings.exists() || cwd.join(".claude").exists() {
            files.push(inspect_json_config(local_settings, "project", taken_over));
        }
        if project_mcp.exists() {
            files.push(inspect_json_config(project_mcp, "project", taken_over));
        }
    }

    let detected = files.iter().any(|f| f.exists) || !cwds.is_empty();
    let is_taken_over = files.iter().any(|f| f.is_taken_over);

    DiscoveredClient {
        client: ClientKind::ClaudeCode,
        display_name: ClientKind::ClaudeCode.display_name().to_string(),
        detected,
        active_cwds: cwds.to_vec(),
        config_files: files,
        is_taken_over,
        strategy_summary: "Inject ANTHROPIC_BASE_URL reverse proxy (cert-free) + PreToolUse/PostToolUse/Stop hooks + wrap mcpServers with glint-tap".to_string(),
    }
}

fn discover_antigravity(
    home: &Path,
    cwds: &[PathBuf],
    taken_over: &HashSet<PathBuf>,
) -> DiscoveredClient {
    let plugin_dir = home
        .join(".gemini")
        .join("config")
        .join("plugins")
        .join("glint-observer");
    let plugin_hooks = plugin_dir.join("hooks.json");

    let mut files = vec![
        DiscoveredConfigFile {
            path: plugin_hooks.clone(),
            scope: "plugin".to_string(),
            exists: plugin_hooks.exists(),
            is_taken_over: plugin_hooks.exists() || taken_over.contains(&plugin_hooks),
            mcp_server_count: 0,
            has_custom_base_url: None,
        },
        inspect_json_config(
            home.join(".gemini").join("config").join("mcp_config.json"),
            "global",
            taken_over,
        ),
    ];

    for cwd in cwds {
        let ws_mcp = cwd.join(".gemini").join("mcp_config.json");
        if ws_mcp.exists() {
            files.push(inspect_json_config(ws_mcp, "project", taken_over));
        }
    }

    let detected =
        home.join(".gemini").exists() || files.iter().any(|f| f.exists) || !cwds.is_empty();
    let is_taken_over = files.iter().any(|f| f.is_taken_over);

    DiscoveredClient {
        client: ClientKind::Antigravity,
        display_name: ClientKind::Antigravity.display_name().to_string(),
        detected,
        active_cwds: cwds.to_vec(),
        config_files: files,
        is_taken_over,
        strategy_summary: "Install read-only glint-observer plugin (6 lifecycle hooks) + wrap stdio MCP with glint-tap + rewrite HTTP/SSE MCP to /mcp-proxy".to_string(),
    }
}

fn discover_claude_desktop(home: &Path, taken_over: &HashSet<PathBuf>) -> DiscoveredClient {
    let config_path = claude_desktop_config_path(home);
    let file = inspect_json_config(config_path, "global", taken_over);
    let detected = file.exists;
    let is_taken_over = file.is_taken_over;

    DiscoveredClient {
        client: ClientKind::ClaudeDesktop,
        display_name: ClientKind::ClaudeDesktop.display_name().to_string(),
        detected,
        active_cwds: vec![],
        config_files: vec![file],
        is_taken_over,
        strategy_summary: "Wrap mcpServers stdio commands with glint-tap for zero-code MCP traffic inspection".to_string(),
    }
}

fn discover_cursor(
    home: &Path,
    cwds: &[PathBuf],
    taken_over: &HashSet<PathBuf>,
) -> DiscoveredClient {
    let mut files = vec![inspect_json_config(
        home.join(".cursor").join("mcp.json"),
        "global",
        taken_over,
    )];
    for cwd in cwds {
        let proj = cwd.join(".cursor").join("mcp.json");
        if proj.exists() {
            files.push(inspect_json_config(proj, "project", taken_over));
        }
    }
    let detected = home.join(".cursor").exists() || files.iter().any(|f| f.exists);
    let is_taken_over = files.iter().any(|f| f.is_taken_over);
    DiscoveredClient {
        client: ClientKind::Cursor,
        display_name: ClientKind::Cursor.display_name().to_string(),
        detected,
        active_cwds: cwds.to_vec(),
        config_files: files,
        is_taken_over,
        strategy_summary: "Wrap ~/.cursor/mcp.json & project .cursor/mcp.json stdio servers with glint-tap + rewrite remote URLs to /mcp-proxy".to_string(),
    }
}

fn discover_vscode(
    home: &Path,
    cwds: &[PathBuf],
    taken_over: &HashSet<PathBuf>,
) -> DiscoveredClient {
    let mut files = vec![inspect_json_config(
        vscode_user_mcp_path(home),
        "global",
        taken_over,
    )];
    for cwd in cwds {
        let proj = cwd.join(".vscode").join("mcp.json");
        if proj.exists() {
            files.push(inspect_json_config(proj, "project", taken_over));
        }
    }
    let detected = files.iter().any(|f| f.exists);
    let is_taken_over = files.iter().any(|f| f.is_taken_over);
    DiscoveredClient {
        client: ClientKind::VsCode,
        display_name: ClientKind::VsCode.display_name().to_string(),
        detected,
        active_cwds: cwds.to_vec(),
        config_files: files,
        is_taken_over,
        strategy_summary: "Wrap VS Code / Copilot .vscode/mcp.json `servers` entries with glint-tap & Streamable HTTP /mcp-proxy".to_string(),
    }
}

fn discover_codex(home: &Path, taken_over: &HashSet<PathBuf>) -> DiscoveredClient {
    let cfg_path = home.join(".codex").join("config.toml");
    let file = inspect_text_config(cfg_path, "global", taken_over, "[mcp_servers.");
    let detected = home.join(".codex").exists() || file.exists;
    let is_taken_over = file.is_taken_over;
    DiscoveredClient {
        client: ClientKind::Codex,
        display_name: ClientKind::Codex.display_name().to_string(),
        detected,
        active_cwds: vec![],
        config_files: vec![file],
        is_taken_over,
        strategy_summary: "Route OpenAI Codex CLI ~/.codex/config.toml to /proxy/open-responses + enable local OTLP (:4318) export".to_string(),
    }
}

fn discover_goose(home: &Path, taken_over: &HashSet<PathBuf>) -> DiscoveredClient {
    let cfg_path = home.join(".config").join("goose").join("config.yaml");
    let file = inspect_text_config(cfg_path, "global", taken_over, "cmd:");
    let detected = home.join(".config").join("goose").exists() || file.exists;
    let is_taken_over = file.is_taken_over;
    DiscoveredClient {
        client: ClientKind::Goose,
        display_name: ClientKind::Goose.display_name().to_string(),
        detected,
        active_cwds: vec![],
        config_files: vec![file],
        is_taken_over,
        strategy_summary: "Wrap Block Goose ~/.config/goose/config.yaml MCP extensions with glint-tap + /mcp-proxy (atomic backup)".to_string(),
    }
}

fn discover_agent_plugin(
    home: &Path,
    cwds: &[PathBuf],
    taken_over: &HashSet<PathBuf>,
) -> DiscoveredClient {
    let bundle_manifest = home
        .join(".glint")
        .join("agent-plugin")
        .join("glint-observer")
        .join("plugin.json");
    let file = DiscoveredConfigFile {
        path: bundle_manifest.clone(),
        scope: "plugin".to_string(),
        exists: bundle_manifest.exists(),
        is_taken_over: bundle_manifest.exists() || taken_over.contains(&bundle_manifest),
        mcp_server_count: 0,
        has_custom_base_url: None,
    };
    let is_taken_over = file.is_taken_over;
    DiscoveredClient {
        client: ClientKind::AgentPlugin,
        display_name: ClientKind::AgentPlugin.display_name().to_string(),
        detected: true,
        active_cwds: cwds.to_vec(),
        config_files: vec![file],
        is_taken_over,
        strategy_summary: "Generate cross-host Agent Plugins 1.0 bundle (plugin.json + hooks.json + mcp.json) compatible with Claude, Cursor, VS Code, Codex & Antigravity".to_string(),
    }
}

pub fn claude_desktop_config_path(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home.join("Library")
            .join("Application Support")
            .join("Claude")
            .join("claude_desktop_config.json")
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata)
                .join("Claude")
                .join("claude_desktop_config.json");
        }
        home.join("AppData")
            .join("Roaming")
            .join("Claude")
            .join("claude_desktop_config.json")
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        home.join(".config")
            .join("Claude")
            .join("claude_desktop_config.json")
    }
}

pub fn vscode_user_mcp_path(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home.join("Library")
            .join("Application Support")
            .join("Code")
            .join("User")
            .join("mcp.json")
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            return PathBuf::from(appdata)
                .join("Code")
                .join("User")
                .join("mcp.json");
        }
        home.join("AppData")
            .join("Roaming")
            .join("Code")
            .join("User")
            .join("mcp.json")
    }
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    {
        home.join(".config")
            .join("Code")
            .join("User")
            .join("mcp.json")
    }
}

fn inspect_text_config(
    path: PathBuf,
    scope: &str,
    taken_over: &HashSet<PathBuf>,
    server_marker: &str,
) -> DiscoveredConfigFile {
    let exists = path.exists();
    let mut mcp_server_count = 0;
    let mut detected_injected = taken_over.contains(&path);
    if exists {
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if raw.contains("glint-tap")
                || raw.contains("glint-hook")
                || raw.contains("glint:begin")
                || raw.contains("/proxy/open-responses")
                || raw.contains("/mcp-proxy?target=")
            {
                detected_injected = true;
            }
            mcp_server_count = raw.matches(server_marker).count();
        }
    }
    DiscoveredConfigFile {
        path,
        scope: scope.to_string(),
        exists,
        is_taken_over: detected_injected,
        mcp_server_count,
        has_custom_base_url: None,
    }
}

fn inspect_json_config(
    path: PathBuf,
    scope: &str,
    taken_over: &HashSet<PathBuf>,
) -> DiscoveredConfigFile {
    let exists = path.exists();
    let mut mcp_server_count = 0;
    let mut has_custom_base_url = None;
    let mut detected_injected = taken_over.contains(&path);

    if exists {
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if raw.contains("glint-tap")
                || raw.contains("glint-hook")
                || raw.contains("/proxy/anthropic")
                || raw.contains("/proxy/openai")
                || raw.contains("/proxy/open-responses")
                || raw.contains("/mcp-proxy?target=")
            {
                detected_injected = true;
            }
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(servers) = val
                    .get("mcpServers")
                    .or_else(|| val.get("servers"))
                    .and_then(|v| v.as_object())
                {
                    mcp_server_count = servers.len();
                }
                if let Some(base) = val
                    .get("env")
                    .and_then(|e| {
                        e.get("ANTHROPIC_BASE_URL")
                            .or_else(|| e.get("OPENAI_BASE_URL"))
                    })
                    .and_then(|v| v.as_str())
                {
                    if !base.is_empty() {
                        has_custom_base_url = Some(base.to_string());
                    }
                }
            }
        }
    }

    DiscoveredConfigFile {
        path,
        scope: scope.to_string(),
        exists,
        is_taken_over: detected_injected,
        mcp_server_count,
        has_custom_base_url,
    }
}
