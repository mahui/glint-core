use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tiktoken_rs::{cl100k_base, CoreBPE};

/// OpenAI Codex default `project_doc_max_bytes` truncation limit (32 KiB).
pub const CODEX_AGENTS_MD_MAX_BYTES: usize = 32 * 1024;
/// Recommended max token budget for a single `SKILL.md` body (Agent Skills spec).
pub const SKILL_BODY_MAX_RECOMMENDED_TOKENS: u32 = 5_000;
/// Warning threshold for total always-loaded system instruction files per turn.
pub const ALWAYS_LOADED_WARN_TOKENS: u32 = 4_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextFileKind {
    AgentsMd,
    ClaudeMd,
    CursorRules,
    CursorMdc,
    CopilotInstructions,
    GeminiMd,
    SkillMd,
    AgentPluginJson,
    ClaudePluginJson,
}

impl ContextFileKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::AgentsMd => "AGENTS.md (AAIF)",
            Self::ClaudeMd => "CLAUDE.md",
            Self::CursorRules => ".cursorrules (Legacy)",
            Self::CursorMdc => ".cursor/rules/*.mdc",
            Self::CopilotInstructions => "Copilot Instructions",
            Self::GeminiMd => "GEMINI.md",
            Self::SkillMd => "Agent Skill (SKILL.md)",
            Self::AgentPluginJson => "Agent Plugins 1.0",
            Self::ClaudePluginJson => "Claude Plugin (.claude-plugin)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AuditSeverity {
    Info,
    Warning,
    Critical,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextFileEntry {
    pub path: String,
    pub relative_path: String,
    pub kind: ContextFileKind,
    pub kind_label: String,
    pub byte_size: usize,
    pub estimated_tokens: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frontmatter_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_name: Option<String>,
    pub always_loaded: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextAuditIssue {
    pub code: String,
    pub severity: AuditSeverity,
    pub title: String,
    pub detail: String,
    pub affected_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceContextAudit {
    pub workspace_path: String,
    pub total_files: usize,
    pub total_bytes: usize,
    pub always_loaded_tokens: u32,
    pub skills_catalog_tokens: u32,
    pub skills_body_tokens: u32,
    pub codex_agents_bytes: usize,
    pub files: Vec<ContextFileEntry>,
    pub issues: Vec<ContextAuditIssue>,
}

fn bpe() -> Option<&'static CoreBPE> {
    static BPE: OnceLock<Option<CoreBPE>> = OnceLock::new();
    BPE.get_or_init(|| cl100k_base().ok()).as_ref()
}

fn count_tokens(text: &str) -> u32 {
    if text.is_empty() {
        return 0;
    }
    if let Some(enc) = bpe() {
        enc.encode_with_special_tokens(text).len() as u32
    } else {
        (text.len() as f64 / 3.8).ceil() as u32
    }
}

/// Audit an AI coding workspace for `AGENTS.md`, `CLAUDE.md`, `.cursorrules`, `.cursor/rules/*.mdc`,
/// `.github/copilot-instructions.md`, `GEMINI.md`, `SKILL.md` (progressive disclosure budget),
/// and `Agent Plugins 1.0` vs `.claude-plugin/` fragmentation.
pub fn audit_workspace_context(workspace_dir: &Path) -> WorkspaceContextAudit {
    let root = workspace_dir
        .canonicalize()
        .unwrap_or_else(|_| workspace_dir.to_path_buf());
    let mut discovered: Vec<(PathBuf, ContextFileKind)> = Vec::new();
    scan_dir(&root, &root, 0, 4, &mut discovered);
    discovered.sort_by(|a, b| a.0.cmp(&b.0));

    let mut files = Vec::new();
    let mut issues = Vec::new();
    let mut total_bytes = 0usize;
    let mut always_loaded_tokens = 0u32;
    let mut skills_catalog_tokens = 0u32;
    let mut skills_body_tokens = 0u32;
    let mut codex_agents_bytes = 0usize;

    let mut agents_md_paths = Vec::new();
    let mut claude_md_paths = Vec::new();
    let mut claude_md_refs_agents = false;
    let mut cursor_rules_paths = Vec::new();
    let mut agent_plugin_paths = Vec::new();
    let mut claude_plugin_paths = Vec::new();

    for (path, kind) in discovered {
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let byte_size = content.len();
        total_bytes += byte_size;
        let total_tokens = count_tokens(&content);

        let mut warnings = Vec::new();
        let mut frontmatter_tokens = None;
        let mut body_tokens = None;
        let mut skill_name = None;
        let always_loaded;

        match kind {
            ContextFileKind::AgentsMd => {
                always_loaded = true;
                always_loaded_tokens += total_tokens;
                codex_agents_bytes += byte_size;
                agents_md_paths.push(rel.clone());
                if byte_size > CODEX_AGENTS_MD_MAX_BYTES {
                    warnings.push(format!(
                        "Exceeds Codex 32 KiB limit ({byte_size} B > 32768 B) — tail instructions will be silently truncated!"
                    ));
                }
            }
            ContextFileKind::ClaudeMd => {
                always_loaded = true;
                always_loaded_tokens += total_tokens;
                claude_md_paths.push(rel.clone());
                if content.contains("@AGENTS.md") || content.contains("AGENTS.md") {
                    claude_md_refs_agents = true;
                }
            }
            ContextFileKind::CursorRules => {
                always_loaded = true;
                always_loaded_tokens += total_tokens;
                cursor_rules_paths.push(rel.clone());
                warnings.push(
                    "Legacy `.cursorrules` format — consider migrating to `.cursor/rules/*.mdc` or `AGENTS.md`."
                        .to_string(),
                );
            }
            ContextFileKind::CursorMdc => {
                let is_always = content.contains("alwaysApply: true");
                always_loaded = is_always;
                if is_always {
                    always_loaded_tokens += total_tokens;
                }
                cursor_rules_paths.push(rel.clone());
            }
            ContextFileKind::CopilotInstructions | ContextFileKind::GeminiMd => {
                always_loaded = true;
                always_loaded_tokens += total_tokens;
            }
            ContextFileKind::SkillMd => {
                always_loaded = false;
                let (fm, body) = split_yaml_frontmatter(&content);
                let fm_tok = fm.map(count_tokens).unwrap_or(0);
                let bd_tok = count_tokens(body);
                frontmatter_tokens = Some(fm_tok);
                body_tokens = Some(bd_tok);
                skills_catalog_tokens += fm_tok;
                skills_body_tokens += bd_tok;

                if let Some(fm_text) = fm {
                    skill_name = extract_yaml_scalar(fm_text, "name");
                    let has_desc = extract_yaml_scalar(fm_text, "description").is_some();
                    if skill_name.is_none() || !has_desc {
                        let msg = "SKILL.md frontmatter missing required `name` or `description` for Level-1 progressive discovery.";
                        warnings.push(msg.to_string());
                        issues.push(ContextAuditIssue {
                            code: "SKILL_MISSING_FRONTMATTER".into(),
                            severity: AuditSeverity::Warning,
                            title: format!("Incomplete frontmatter in {rel}"),
                            detail: msg.to_string(),
                            affected_paths: vec![rel.clone()],
                        });
                    }
                } else {
                    let msg = "SKILL.md has no YAML frontmatter (`---`) — agents cannot index Level-1 metadata without loading the entire file.";
                    warnings.push(msg.to_string());
                    issues.push(ContextAuditIssue {
                        code: "SKILL_MISSING_FRONTMATTER".into(),
                        severity: AuditSeverity::Warning,
                        title: format!("Missing YAML frontmatter in {rel}"),
                        detail: msg.to_string(),
                        affected_paths: vec![rel.clone()],
                    });
                }

                if bd_tok > SKILL_BODY_MAX_RECOMMENDED_TOKENS {
                    let msg = format!(
                        "SKILL.md body is {bd_tok} tokens (> {SKILL_BODY_MAX_RECOMMENDED_TOKENS} recommended); move reference docs into `references/` for Level-3 lazy loading."
                    );
                    warnings.push(msg.clone());
                    issues.push(ContextAuditIssue {
                        code: "SKILL_OVER_5K_BUDGET".into(),
                        severity: AuditSeverity::Warning,
                        title: format!("Oversized Skill body ({bd_tok} tok): {rel}"),
                        detail: msg,
                        affected_paths: vec![rel.clone()],
                    });
                }
            }
            ContextFileKind::AgentPluginJson => {
                always_loaded = false;
                agent_plugin_paths.push(rel.clone());
            }
            ContextFileKind::ClaudePluginJson => {
                always_loaded = false;
                claude_plugin_paths.push(rel.clone());
            }
        }

        files.push(ContextFileEntry {
            path: path.to_string_lossy().into_owned(),
            relative_path: rel,
            kind,
            kind_label: kind.label().to_string(),
            byte_size,
            estimated_tokens: total_tokens,
            frontmatter_tokens,
            body_tokens,
            skill_name,
            always_loaded,
            warnings,
        });
    }

    // Cross-file checks
    // 1. Silent Shadowing: AGENTS.md + CLAUDE.md without `@AGENTS.md` import
    if !agents_md_paths.is_empty() && !claude_md_paths.is_empty() && !claude_md_refs_agents {
        let mut affected = agents_md_paths.clone();
        affected.extend(claude_md_paths.clone());
        issues.push(ContextAuditIssue {
            code: "SILENT_SHADOWING".into(),
            severity: AuditSeverity::Warning,
            title: "AGENTS.md & CLAUDE.md divergence risk (Silent Shadowing)".into(),
            detail: "Claude Code does not natively auto-load `AGENTS.md` when `CLAUDE.md` exists. Add `@AGENTS.md` inside `CLAUDE.md` to prevent silent rule drift across Claude Code, Codex, Cursor, and Antigravity.".into(),
            affected_paths: affected,
        });
    }

    // 2. Silent Shadowing: AGENTS.md + legacy .cursorrules
    if !agents_md_paths.is_empty() && !cursor_rules_paths.is_empty() {
        let mut affected = agents_md_paths.clone();
        affected.extend(cursor_rules_paths.clone());
        issues.push(ContextAuditIssue {
            code: "SILENT_SHADOWING".into(),
            severity: AuditSeverity::Info,
            title: "Dual Cursor rules + AGENTS.md detected".into(),
            detail: "Both `AGENTS.md` and Cursor rule files exist; Cursor may inject both, duplicating instructions and increasing per-turn baseline tokens.".into(),
            affected_paths: affected,
        });
    }

    // 3. Codex 32 KiB combined AGENTS.md truncation
    if codex_agents_bytes > CODEX_AGENTS_MD_MAX_BYTES {
        issues.push(ContextAuditIssue {
            code: "CODEX_32K_TRUNCATION".into(),
            severity: AuditSeverity::Critical,
            title: format!(
                "Combined AGENTS.md size ({:.1} KiB) exceeds Codex 32 KiB limit",
                codex_agents_bytes as f64 / 1024.0
            ),
            detail: "OpenAI Codex CLI caps combined hierarchical `AGENTS.md` files at 32 KiB (`project_doc_max_bytes`). Lower-priority instructions will be silently dropped unless trimmed or offloaded into on-demand `SKILL.md` skills.".into(),
            affected_paths: agents_md_paths.clone(),
        });
    }

    // 4. High always-loaded baseline token tax
    if always_loaded_tokens > ALWAYS_LOADED_WARN_TOKENS {
        issues.push(ContextAuditIssue {
            code: "HIGH_BASELINE_TOKENS".into(),
            severity: AuditSeverity::Warning,
            title: format!(
                "High always-loaded instruction baseline ({always_loaded_tokens} tokens/turn)"
            ),
            detail: "Always-loaded workspace rules are re-sent on every LLM turn. Move task-specific procedures into progressive-disclosure `SKILL.md` skills to cut prompt bloat.".into(),
            affected_paths: files
                .iter()
                .filter(|f| f.always_loaded)
                .map(|f| f.relative_path.clone())
                .collect(),
        });
    }

    // 5. Agent Plugins 1.0 vs `.claude-plugin/` fragmentation
    if !claude_plugin_paths.is_empty() && agent_plugin_paths.is_empty() {
        issues.push(ContextAuditIssue {
            code: "PLUGIN_FORMAT_FRAGMENTATION".into(),
            severity: AuditSeverity::Info,
            title: "Claude-specific `.claude-plugin/plugin.json` detected".into(),
            detail: "Consider dual-shipping a cross-host Agent Plugins 1.0 manifest (`plugin.json` + `hooks.json` + `mcp.json`) for portability across Cursor, VS Code, Codex, and Antigravity.".into(),
            affected_paths: claude_plugin_paths,
        });
    }

    WorkspaceContextAudit {
        workspace_path: root.to_string_lossy().into_owned(),
        total_files: files.len(),
        total_bytes,
        always_loaded_tokens,
        skills_catalog_tokens,
        skills_body_tokens,
        codex_agents_bytes,
        files,
        issues,
    }
}

fn scan_dir(
    root: &Path,
    dir: &Path,
    depth: usize,
    max_depth: usize,
    out: &mut Vec<(PathBuf, ContextFileKind)>,
) {
    if depth > max_depth {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        if path.is_dir() {
            if matches!(
                name,
                ".git" | "node_modules" | "target" | "dist" | "build" | ".venv" | "__pycache__" | ".next"
            ) {
                continue;
            }
            scan_dir(root, &path, depth + 1, max_depth, out);
            continue;
        }

        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");

        if name.eq_ignore_ascii_case("AGENTS.md") || name.eq_ignore_ascii_case("AGENTS.override.md")
        {
            out.push((path, ContextFileKind::AgentsMd));
        } else if name.eq_ignore_ascii_case("CLAUDE.md")
            || name.eq_ignore_ascii_case("CLAUDE.local.md")
        {
            out.push((path, ContextFileKind::ClaudeMd));
        } else if name == ".cursorrules" {
            out.push((path, ContextFileKind::CursorRules));
        } else if rel.contains(".cursor/rules/") && name.ends_with(".mdc") {
            out.push((path, ContextFileKind::CursorMdc));
        } else if rel == ".github/copilot-instructions.md" {
            out.push((path, ContextFileKind::CopilotInstructions));
        } else if name.eq_ignore_ascii_case("GEMINI.md") {
            out.push((path, ContextFileKind::GeminiMd));
        } else if name.eq_ignore_ascii_case("SKILL.md") {
            out.push((path, ContextFileKind::SkillMd));
        } else if name == "plugin.json" {
            if rel.contains(".claude-plugin/") {
                out.push((path, ContextFileKind::ClaudePluginJson));
            } else if rel.contains(".agent-plugin/")
                || rel.contains("plugins/")
                || depth <= 1
            {
                out.push((path, ContextFileKind::AgentPluginJson));
            }
        }
    }
}

fn split_yaml_frontmatter(content: &str) -> (Option<&str>, &str) {
    let trimmed = content.trim_start_matches('\u{feff}');
    if let Some(after_open) = trimmed.strip_prefix("---") {
        let after_nl = after_open
            .strip_prefix("\r\n")
            .or_else(|| after_open.strip_prefix('\n'));
        if let Some(rest) = after_nl {
            if let Some(end_idx) = rest.find("\n---") {
                let fm = &rest[..end_idx];
                let body = &rest[end_idx + 4..];
                return (Some(fm), body.trim_start_matches(['\r', '\n']));
            }
        }
    }
    (None, content)
}

fn extract_yaml_scalar(frontmatter: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}:");
    for line in frontmatter.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix(&prefix) {
            let val = rest.trim().trim_matches(['"', '\'']).trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_workspace_context_auditor_detects_shadowing_32k_and_oversized_skill() {
        let tmp = std::env::temp_dir().join(format!("glint-audit-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(tmp.join(".agents/skills/huge-skill")).unwrap();
        std::fs::create_dir_all(tmp.join(".claude-plugin")).unwrap();

        // > 32 KiB AGENTS.md
        let big_agents = format!("# Project Rules\n{}", "Do not skip unit tests. ".repeat(1600));
        assert!(big_agents.len() > CODEX_AGENTS_MD_MAX_BYTES);
        std::fs::write(tmp.join("AGENTS.md"), &big_agents).unwrap();

        // Separate CLAUDE.md without @AGENTS.md -> triggers SILENT_SHADOWING
        std::fs::write(tmp.join("CLAUDE.md"), "# Claude local instructions\nAlways format with rustfmt.").unwrap();

        // Oversized SKILL.md > 5,000 tokens
        let huge_skill = format!(
            "---\nname: huge-skill\ndescription: A massive skill body\n---\n{}",
            "Step details explaining database migrations and schema validation. ".repeat(600)
        );
        std::fs::write(tmp.join(".agents/skills/huge-skill/SKILL.md"), &huge_skill).unwrap();

        // Claude-only plugin.json
        std::fs::write(tmp.join(".claude-plugin/plugin.json"), r#"{"name":"demo"}"#).unwrap();

        let report = audit_workspace_context(&tmp);
        assert_eq!(report.total_files, 4);
        assert!(report.codex_agents_bytes > CODEX_AGENTS_MD_MAX_BYTES);
        assert!(report.issues.iter().any(|i| i.code == "SILENT_SHADOWING"));
        assert!(report.issues.iter().any(|i| i.code == "CODEX_32K_TRUNCATION"));
        assert!(report.issues.iter().any(|i| i.code == "SKILL_OVER_5K_BUDGET"));
        assert!(report
            .issues
            .iter()
            .any(|i| i.code == "PLUGIN_FORMAT_FRAGMENTATION"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
