use dashmap::DashMap;
use glint_protocol::{ContentBlock, UnifiedMessage};
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// Default LRU/capacity bound on `end_state_to_turn` (spec §3.3).
pub const DEFAULT_MAX_ENTRIES: usize = 10_000;
/// Default 24-hour TTL for prefix tree index entries (spec §3.3).
pub const DEFAULT_TTL_MS: i64 = 24 * 60 * 60 * 1000;
/// Default 60-second active window for `/compact` fallback session attachment (spec §3.3).
pub const DEFAULT_FALLBACK_WINDOW_MS: i64 = 60 * 1000;

#[derive(Debug, Clone)]
pub struct TurnLink {
    pub turn_id: String,
    pub session_id: String,
    pub last_access_ms: i64,
}

#[derive(Debug, Clone)]
struct FallbackSession {
    session_id: String,
    last_active_ms: i64,
}

/// Resolution result returned before a turn streams its output.
#[derive(Debug, Clone)]
pub struct PrefixResolution {
    pub session_id: String,
    pub parent_turn_id: Option<String>,
    pub context_compacted: bool,
    pub system_hash: [u8; 32],
    /// Final input chain hash `H[k]`, used once the assistant finishes to compute `end_hash`.
    pub input_tip_hash: [u8; 32],
    pub prefix_hash_hex: String,
}

/// Concurrent Merkle prefix hash tree index supporting parallel sub-agents & `/compact` fallback.
pub struct TreeIndex {
    /// `end_hash -> TurnLink` (bounded LRU up to 10,000 entries / 24 hours).
    end_state_to_turn: DashMap<[u8; 32], TurnLink>,
    /// Context compaction fallback: `(client_id, system_hash) -> FallbackSession` (60s window).
    session_fallback: DashMap<(String, [u8; 32]), FallbackSession>,
    max_entries: usize,
    ttl_ms: i64,
    fallback_window_ms: i64,
}

impl Default for TreeIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl TreeIndex {
    pub fn new() -> Self {
        Self::with_limits(
            DEFAULT_MAX_ENTRIES,
            DEFAULT_TTL_MS,
            DEFAULT_FALLBACK_WINDOW_MS,
        )
    }

    pub fn with_limits(max_entries: usize, ttl_ms: i64, fallback_window_ms: i64) -> Self {
        Self {
            end_state_to_turn: DashMap::new(),
            session_fallback: DashMap::new(),
            max_entries,
            ttl_ms,
            fallback_window_ms,
        }
    }

    /// Resolve `(session_id, parent_turn_id, context_compacted)` from incoming system + input messages.
    pub fn resolve_prefix(
        &self,
        client_id: &str,
        system_blocks: &[ContentBlock],
        input_messages: &[UnifiedMessage],
        now_ms: i64,
    ) -> PrefixResolution {
        let chain = compute_hash_chain(system_blocks, input_messages);
        let system_hash = chain[0];
        let input_tip_hash = *chain.last().unwrap_or(&system_hash);
        let k = input_messages.len();

        // Reverse longest prefix match: i from k-1 down to 1 (spec §3.3).
        // Handles multiple parallel tool calls appending multiple tool_result messages in one turn.
        let mut matched: Option<(String, String)> = None;
        if k >= 2 {
            for i in (1..k).rev() {
                if let Some(mut entry) = self.end_state_to_turn.get_mut(&chain[i]) {
                    if now_ms - entry.last_access_ms <= self.ttl_ms {
                        entry.last_access_ms = now_ms;
                        matched = Some((entry.session_id.clone(), entry.turn_id.clone()));
                        break;
                    }
                }
            }
        }
        // Also check H[k] in case of exact identical prompt retry with 1 message
        if matched.is_none() && k >= 1 {
            if let Some(mut entry) = self.end_state_to_turn.get_mut(&chain[k]) {
                if now_ms - entry.last_access_ms <= self.ttl_ms {
                    entry.last_access_ms = now_ms;
                    matched = Some((entry.session_id.clone(), entry.turn_id.clone()));
                }
            }
        }

        let (session_id, parent_turn_id, context_compacted) = if let Some((sid, pid)) = matched {
            self.session_fallback.insert(
                (client_id.to_string(), system_hash),
                FallbackSession {
                    session_id: sid.clone(),
                    last_active_ms: now_ms,
                },
            );
            (sid, Some(pid), false)
        } else {
            // Check 60s fallback for `/compact` or history truncation (spec §3.3)
            let key = (client_id.to_string(), system_hash);
            if let Some(mut fb) = self.session_fallback.get_mut(&key) {
                if now_ms - fb.last_active_ms <= self.fallback_window_ms {
                    fb.last_active_ms = now_ms;
                    let sid = fb.session_id.clone();
                    // Mark Context Compacted when there is an active recent session with same system prompt
                    (sid, None, true)
                } else {
                    let sid = uuid::Uuid::new_v4().to_string();
                    fb.session_id = sid.clone();
                    fb.last_active_ms = now_ms;
                    (sid, None, false)
                }
            } else {
                let sid = uuid::Uuid::new_v4().to_string();
                self.session_fallback.insert(
                    key,
                    FallbackSession {
                        session_id: sid.clone(),
                        last_active_ms: now_ms,
                    },
                );
                (sid, None, false)
            }
        };

        PrefixResolution {
            session_id,
            parent_turn_id,
            context_compacted,
            system_hash,
            input_tip_hash,
            prefix_hash_hex: hex::encode(input_tip_hash),
        }
    }

    /// Record completed turn's `end_hash = SHA256(H[k] || canonical(output))` into the Merkle index.
    pub fn record_completion(
        &self,
        resolution: &PrefixResolution,
        client_id: &str,
        turn_id: &str,
        output_message: &UnifiedMessage,
        now_ms: i64,
    ) -> String {
        let end_hash = chain_step(&resolution.input_tip_hash, &canonicalize_message(output_message));
        self.end_state_to_turn.insert(
            end_hash,
            TurnLink {
                turn_id: turn_id.to_string(),
                session_id: resolution.session_id.clone(),
                last_access_ms: now_ms,
            },
        );
        self.session_fallback.insert(
            (client_id.to_string(), resolution.system_hash),
            FallbackSession {
                session_id: resolution.session_id.clone(),
                last_active_ms: now_ms,
            },
        );
        self.evict_if_needed(now_ms);
        hex::encode(end_hash)
    }

    /// Hydrate an existing turn's `end_hash` from SQLite on application startup.
    pub fn hydrate_end_hash(
        &self,
        end_hash_hex: &str,
        turn_id: String,
        session_id: String,
        timestamp_ms: i64,
    ) {
        if let Ok(bytes) = hex::decode(end_hash_hex) {
            if bytes.len() == 32 {
                let mut arr = [0u8; 32];
                arr.copy_from_slice(&bytes);
                self.end_state_to_turn.insert(
                    arr,
                    TurnLink {
                        turn_id,
                        session_id,
                        last_access_ms: timestamp_ms,
                    },
                );
            }
        }
    }

    /// Number of indexed end states.
    pub fn len(&self) -> usize {
        self.end_state_to_turn.len()
    }

    pub fn is_empty(&self) -> bool {
        self.end_state_to_turn.is_empty()
    }

    fn evict_if_needed(&self, now_ms: i64) {
        // First prune expired entries (> 24h TTL)
        if self.end_state_to_turn.len() > self.max_entries {
            self.end_state_to_turn
                .retain(|_, v| now_ms - v.last_access_ms <= self.ttl_ms);
        }
        // If still over capacity, evict oldest ~10%
        if self.end_state_to_turn.len() > self.max_entries {
            let mut entries: Vec<([u8; 32], i64)> = self
                .end_state_to_turn
                .iter()
                .map(|r| (*r.key(), r.value().last_access_ms))
                .collect();
            entries.sort_by_key(|(_, ts)| *ts);
            let remove_count = (self.end_state_to_turn.len() - self.max_entries)
                .max(self.max_entries / 10);
            for (k, _) in entries.into_iter().take(remove_count) {
                self.end_state_to_turn.remove(&k);
            }
        }
    }
}

/// Compute `H[0..=k]` where `H[0] = SHA256(canonical(system))` and `H[i] = SHA256(H[i-1] || canonical(M_i))`.
pub fn compute_hash_chain(
    system_blocks: &[ContentBlock],
    input_messages: &[UnifiedMessage],
) -> Vec<[u8; 32]> {
    let mut chain = Vec::with_capacity(input_messages.len() + 1);
    let h0 = sha256_bytes(canonicalize_system(system_blocks).as_bytes());
    chain.push(h0);

    let mut prev = h0;
    for msg in input_messages {
        let canon = canonicalize_message(msg);
        prev = chain_step(&prev, &canon);
        chain.push(prev);
    }
    chain
}

fn chain_step(prev: &[u8; 32], canonical_msg: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(prev);
    hasher.update(b"|");
    hasher.update(canonical_msg.as_bytes());
    hasher.finalize().into()
}

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

fn timestamp_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?\b")
            .unwrap()
    })
}

/// Normalize text for anti-jitter hashing: strip timestamps, trim, collapse whitespace runs.
fn normalize_text(text: &str) -> String {
    let no_ts = timestamp_regex().replace_all(text, "<TS>");
    no_ts.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Canonical JSON with deterministically sorted object keys.
fn canonical_json(val: &Value) -> String {
    match val {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(&normalize_text(s)).unwrap_or_default(),
        Value::Array(arr) => {
            let items: Vec<String> = arr.iter().map(canonical_json).collect();
            format!("[{}]", items.join(","))
        }
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            let items: Vec<String> = sorted
                .into_iter()
                // Strip cache_control keys wherever they appear
                .filter(|(k, _)| k.as_str() != "cache_control")
                .map(|(k, v)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap_or_default(),
                        canonical_json(v)
                    )
                })
                .collect();
            format!("{{{}}}", items.join(","))
        }
    }
}

/// Canonicalize system blocks (strips `cache_control`, timestamps, whitespace jitter).
pub fn canonicalize_system(blocks: &[ContentBlock]) -> String {
    let texts: Vec<String> = blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text, .. } => {
                let n = normalize_text(text);
                if n.is_empty() {
                    None
                } else {
                    Some(n)
                }
            }
            _ => None,
        })
        .collect();
    format!("system:{}", texts.join("\n"))
}

/// Semantic canonicalization of a message (spec §3.3):
/// - Strips `cache_control`, `Thinking` blocks, timestamps, and whitespace differences.
/// - Hashes `(role, trimmed_text, sorted_tool_calls(id, name, canonical_json), tool_result)`.
/// - Multimedia Base64 images use ONLY first 1KB + total byte length.
pub fn canonicalize_message(msg: &UnifiedMessage) -> String {
    let mut texts = Vec::new();
    let mut tool_calls: Vec<(String, String, String)> = Vec::new();
    let mut tool_results: Vec<(String, String)> = Vec::new();
    let mut images: Vec<String> = Vec::new();

    for b in &msg.blocks {
        match b {
            ContentBlock::Text { text, .. } => {
                let n = normalize_text(text);
                if !n.is_empty() {
                    texts.push(n);
                }
            }
            ContentBlock::Thinking { .. } => {
                // Explicitly stripped per spec §3.3 (thinking blocks are omitted or differ on subsequent turns)
            }
            ContentBlock::ToolCall {
                id,
                name,
                arguments,
                ..
            } => {
                tool_calls.push((id.clone(), name.clone(), canonical_json(arguments)));
            }
            ContentBlock::ToolResult {
                tool_call_id,
                content,
                ..
            } => {
                tool_results.push((tool_call_id.clone(), normalize_text(content)));
            }
            ContentBlock::Image {
                media_type,
                data,
                byte_size,
                ..
            } => {
                // First 1KB + total byte length (spec §3.3)
                let prefix_end = data.len().min(1024);
                let mut end = prefix_end;
                while end > 0 && !data.is_char_boundary(end) {
                    end -= 1;
                }
                let len = if *byte_size > 0 {
                    *byte_size
                } else {
                    data.len()
                };
                images.push(format!("img:{media_type}:{len}:{}", &data[..end]));
            }
        }
    }

    tool_calls.sort();
    tool_results.sort();

    let tc_str = tool_calls
        .into_iter()
        .map(|(id, name, args)| format!("{id}:{name}:{args}"))
        .collect::<Vec<_>>()
        .join(";");
    let tr_str = tool_results
        .into_iter()
        .map(|(id, content)| format!("{id}:{content}"))
        .collect::<Vec<_>>()
        .join(";");

    format!(
        "role={}|text={}|tc={}|tr={}|img={}",
        msg.role.as_str(),
        texts.join("\n"),
        tc_str,
        tr_str,
        images.join(",")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use glint_protocol::Role;
    use serde_json::json;

    #[test]
    fn test_merkle_tree_chains_multi_turn_and_parallel_tool_results() {
        let index = TreeIndex::new();
        let sys = vec![ContentBlock::Text {
            text: "You are a coding agent. Current time: 2026-12-30T10:00:00Z".into(),
            cache_control: Some(json!({"type": "ephemeral"})),
            truncated: None,
        }];

        // Turn 1: user asks question, assistant emits thinking + 2 parallel tool calls
        let t1_in = vec![UnifiedMessage::text(Role::User, "Inspect Cargo.toml and README")];
        let r1 = index.resolve_prefix("claude-code", &sys, &t1_in, 1000);
        assert!(r1.parent_turn_id.is_none());
        assert!(!r1.context_compacted);

        let t1_out = UnifiedMessage::new(
            Role::Assistant,
            vec![
                ContentBlock::thinking("Let me read both files concurrently."),
                ContentBlock::ToolCall {
                    id: "tc_1".into(),
                    name: "read_file".into(),
                    arguments: json!({"path": "Cargo.toml", "encoding": "utf8"}),
                    raw_arguments: None,
                },
                ContentBlock::ToolCall {
                    id: "tc_2".into(),
                    name: "read_file".into(),
                    arguments: json!({"path": "README.md"}),
                    raw_arguments: None,
                },
            ],
        );
        index.record_completion(&r1, "claude-code", "turn-1", &t1_out, 1500);

        // Turn 2: client drops Thinking block, reorders JSON keys, updates timestamp, adds TWO tool_result messages
        let sys_t2 = vec![ContentBlock::Text {
            text: "You are a coding agent. Current time: 2026-12-30T10:00:05Z".into(),
            cache_control: None,
            truncated: None,
        }];
        let t2_in = vec![
            UnifiedMessage::text(Role::User, "  Inspect  Cargo.toml  and  README  "),
            UnifiedMessage::new(
                Role::Assistant,
                vec![
                    ContentBlock::ToolCall {
                        id: "tc_2".into(),
                        name: "read_file".into(),
                        arguments: json!({"path": "README.md"}),
                        raw_arguments: None,
                    },
                    ContentBlock::ToolCall {
                        id: "tc_1".into(),
                        name: "read_file".into(),
                        arguments: json!({"encoding": "utf8", "path": "Cargo.toml"}),
                        raw_arguments: None,
                    },
                ],
            ),
            UnifiedMessage::new(
                Role::Tool,
                vec![ContentBlock::ToolResult {
                    tool_call_id: "tc_1".into(),
                    name: Some("read_file".into()),
                    content: "[workspace]".into(),
                    is_error: false,
                    cache_control: None,
                    truncated: None,
                }],
            ),
            UnifiedMessage::new(
                Role::Tool,
                vec![ContentBlock::ToolResult {
                    tool_call_id: "tc_2".into(),
                    name: Some("read_file".into()),
                    content: "# Glint".into(),
                    is_error: false,
                    cache_control: None,
                    truncated: None,
                }],
            ),
        ];

        let r2 = index.resolve_prefix("claude-code", &sys_t2, &t2_in, 2000);
        assert_eq!(r2.session_id, r1.session_id);
        assert_eq!(r2.parent_turn_id.as_deref(), Some("turn-1"));
        assert!(!r2.context_compacted);

        // Turn 3: `/compact` happens 20s later -> prefix broken, same client + system -> same session & Context Compacted!
        let t3_in = vec![UnifiedMessage::text(
            Role::User,
            "Summary of earlier conversation: we read Cargo.toml",
        )];
        let r3 = index.resolve_prefix("claude-code", &sys_t2, &t3_in, 22_000);
        assert_eq!(r3.session_id, r1.session_id);
        assert!(r3.parent_turn_id.is_none());
        assert!(r3.context_compacted);
    }

    #[test]
    fn test_concurrent_subagents_get_independent_sessions() {
        let index = TreeIndex::new();
        let sys_a = vec![ContentBlock::text("Agent A: planner")];
        let sys_b = vec![ContentBlock::text("Agent B: code reviewer")];

        let ra = index.resolve_prefix("claude-code", &sys_a, &[UnifiedMessage::text(Role::User, "Plan")], 1000);
        let rb = index.resolve_prefix("claude-code", &sys_b, &[UnifiedMessage::text(Role::User, "Review")], 1050);
        assert_ne!(ra.session_id, rb.session_id);
    }
}
