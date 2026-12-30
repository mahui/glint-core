use glint_protocol::{
    maybe_truncate_field, sha256_hex, A2aEvent, A2aTaskState, AgUiEvent, ContentBlock, HookEvent,
    HookEventType, McpEvent, Provider, SessionSummary, TapDirection, TapProtocol, TurnSummary,
    UnifiedTurn, UnifiedUsage, UI_TRUNCATE_THRESHOLD_BYTES,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use thiserror::Error;

/// Default retention policy per spec §7: 30 days or 2GB max storage.
pub const DEFAULT_RETENTION_DAYS: u32 = 30;
pub const DEFAULT_MAX_STORAGE_BYTES: u64 = 2 * 1024 * 1024 * 1024; // 2 GB

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("blob not found: {0}")]
    BlobNotFound(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageStats {
    pub session_count: u64,
    pub turn_count: u64,
    pub mcp_event_count: u64,
    pub blob_count: u64,
    pub total_raw_bytes: u64,
    pub total_compressed_bytes: u64,
    pub compression_ratio: f64,
    pub db_file_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanupReport {
    pub deleted_turns: usize,
    pub deleted_sessions: usize,
    pub deleted_blobs: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamRouteRecord {
    pub route_key: String,
    pub target_base_url: String,
    pub client_name: String,
}

/// Thread-safe SQLite (WAL) + Zstd deduplicated Blob store (spec §3.5).
pub struct GlintStorage {
    conn: Mutex<Connection>,
    db_path: Option<PathBuf>,
}

impl GlintStorage {
    /// Open or create a persistent SQLite database in WAL mode.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(&path)?;
        let storage = Self {
            conn: Mutex::new(conn),
            db_path: Some(path),
        };
        storage.init_schema()?;
        Ok(storage)
    }

    /// Open an in-memory SQLite database (ideal for unit/integration tests).
    pub fn open_in_memory() -> Result<Self, StorageError> {
        let conn = Connection::open_in_memory()?;
        let storage = Self {
            conn: Mutex::new(conn),
            db_path: None,
        };
        storage.init_schema()?;
        Ok(storage)
    }

    fn init_schema(&self) -> Result<(), StorageError> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA busy_timeout = 5000;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                client_name TEXT NOT NULL,
                workspace_path TEXT,
                started_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL,
                total_cost_usd REAL NOT NULL DEFAULT 0.0,
                turn_count INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS turns (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                parent_turn_id TEXT,
                is_replay INTEGER NOT NULL DEFAULT 0,
                context_compacted INTEGER NOT NULL DEFAULT 0,
                provider TEXT NOT NULL,
                model TEXT NOT NULL,
                ttft_ms INTEGER NOT NULL DEFAULT 0,
                total_ms INTEGER NOT NULL DEFAULT 0,
                tps REAL NOT NULL DEFAULT 0.0,
                tools_schema_tokens INTEGER NOT NULL DEFAULT 0,
                system_tokens INTEGER NOT NULL DEFAULT 0,
                input_tokens INTEGER NOT NULL DEFAULT 0,
                cached_input_tokens INTEGER NOT NULL DEFAULT 0,
                cache_write_tokens INTEGER NOT NULL DEFAULT 0,
                output_tokens INTEGER NOT NULL DEFAULT 0,
                reasoning_tokens INTEGER NOT NULL DEFAULT 0,
                cost_usd REAL NOT NULL DEFAULT 0.0,
                prefix_hash TEXT,
                end_hash TEXT,
                status_code INTEGER NOT NULL DEFAULT 200,
                has_error INTEGER NOT NULL DEFAULT 0,
                error_message TEXT,
                preview TEXT NOT NULL DEFAULT '',
                culprit_message_index INTEGER,
                created_at INTEGER NOT NULL,
                turn_blob_hash TEXT NOT NULL,
                raw_request_blob_hash TEXT,
                raw_response_blob_hash TEXT,
                security_alert_count INTEGER NOT NULL DEFAULT 0,
                FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_turns_session ON turns(session_id, created_at);
            CREATE INDEX IF NOT EXISTS idx_turns_created ON turns(created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_turns_end_hash ON turns(end_hash);

            CREATE TABLE IF NOT EXISTS mcp_events (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                linked_turn_id TEXT,
                client_name TEXT NOT NULL,
                server_name TEXT NOT NULL,
                direction TEXT NOT NULL,
                method TEXT NOT NULL,
                tool_name TEXT,
                rpc_id TEXT,
                duration_ms INTEGER,
                payload_bytes INTEGER NOT NULL DEFAULT 0,
                is_error INTEGER NOT NULL DEFAULT 0,
                timestamp_ms INTEGER NOT NULL,
                raw_blob_hash TEXT,
                preview TEXT,
                protocol TEXT NOT NULL DEFAULT 'mcp',
                traceparent TEXT,
                mcp_protocol_version TEXT,
                result_type TEXT,
                task_id TEXT,
                ui_resource_uri TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_mcp_session ON mcp_events(session_id, timestamp_ms);
            CREATE INDEX IF NOT EXISTS idx_mcp_turn ON mcp_events(linked_turn_id);

            CREATE TABLE IF NOT EXISTS hook_events (
                id TEXT PRIMARY KEY,
                session_id TEXT,
                client_name TEXT NOT NULL,
                event_type TEXT NOT NULL,
                workspace_path TEXT,
                tool_name TEXT,
                tool_call_id TEXT,
                timestamp_ms INTEGER NOT NULL,
                payload_blob_hash TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_hooks_session ON hook_events(session_id, timestamp_ms);

            CREATE TABLE IF NOT EXISTS a2a_events (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                linked_turn_id TEXT,
                remote_agent_url TEXT NOT NULL,
                agent_name TEXT,
                a2a_version TEXT,
                operation TEXT NOT NULL,
                task_id TEXT,
                task_state TEXT NOT NULL,
                has_signed_card INTEGER NOT NULL DEFAULT 0,
                artifact_count INTEGER NOT NULL DEFAULT 0,
                duration_ms INTEGER,
                payload_bytes INTEGER NOT NULL DEFAULT 0,
                is_error INTEGER NOT NULL DEFAULT 0,
                timestamp_ms INTEGER NOT NULL,
                preview TEXT,
                raw_blob_hash TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_a2a_session ON a2a_events(session_id, timestamp_ms);

            CREATE TABLE IF NOT EXISTS ag_ui_events (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                run_id TEXT,
                thread_id TEXT,
                event_type TEXT NOT NULL,
                is_a2ui INTEGER NOT NULL DEFAULT 0,
                is_interrupt INTEGER NOT NULL DEFAULT 0,
                patch_ops_count INTEGER NOT NULL DEFAULT 0,
                timestamp_ms INTEGER NOT NULL,
                payload_bytes INTEGER NOT NULL DEFAULT 0,
                preview TEXT,
                payload_json TEXT
            );

            CREATE INDEX IF NOT EXISTS idx_agui_session ON ag_ui_events(session_id, timestamp_ms);

            CREATE TABLE IF NOT EXISTS blobs (
                sha256 TEXT PRIMARY KEY,
                compressed_data BLOB NOT NULL,
                raw_bytes INTEGER NOT NULL,
                created_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS upstream_routes (
                route_key TEXT PRIMARY KEY,
                target_base_url TEXT NOT NULL,
                client_name TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            ",
        )?;

        // Safe forward migrations for existing v1.0 databases
        for stmt in [
            "ALTER TABLE turns ADD COLUMN security_alert_count INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE mcp_events ADD COLUMN protocol TEXT NOT NULL DEFAULT 'mcp'",
            "ALTER TABLE mcp_events ADD COLUMN traceparent TEXT",
            "ALTER TABLE mcp_events ADD COLUMN mcp_protocol_version TEXT",
            "ALTER TABLE mcp_events ADD COLUMN result_type TEXT",
            "ALTER TABLE mcp_events ADD COLUMN task_id TEXT",
            "ALTER TABLE mcp_events ADD COLUMN ui_resource_uri TEXT",
        ] {
            let _ = conn.execute(stmt, []);
        }
        Ok(())
    }

    /// Store raw bytes into the Zstd-compressed content-addressed `blobs` table.
    /// Deduplicates automatically via SHA-256 primary key (~80% space savings).
    pub fn put_blob(&self, raw: &[u8]) -> Result<String, StorageError> {
        let hash = sha256_hex(raw);
        let compressed = zstd::bulk::compress(raw, 3)?;
        let now = chrono::Utc::now().timestamp_millis();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO blobs (sha256, compressed_data, raw_bytes, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![hash, compressed, raw.len() as i64, now],
        )?;
        Ok(hash)
    }

    /// Store pre-compressed Zstd bytes (e.g. offloaded >256KB file from `glint-tap`).
    pub fn put_precompressed_zst_file(&self, path: &Path) -> Result<(String, usize), StorageError> {
        let compressed = std::fs::read(path)?;
        let raw = zstd::stream::decode_all(compressed.as_slice())?;
        let raw_len = raw.len();
        let hash = self.put_blob(&raw)?;
        Ok((hash, raw_len))
    }

    /// Retrieve and decompress a blob by SHA-256 hash.
    pub fn get_blob(&self, sha256: &str) -> Result<Vec<u8>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let row: Option<(Vec<u8>, i64)> = conn
            .query_row(
                "SELECT compressed_data, raw_bytes FROM blobs WHERE sha256 = ?1",
                params![sha256],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        let Some((compressed, raw_bytes)) = row else {
            return Err(StorageError::BlobNotFound(sha256.to_string()));
        };
        let capacity = (raw_bytes as usize).max(1024);
        let raw = zstd::bulk::decompress(&compressed, capacity)
            .or_else(|_| zstd::stream::decode_all(compressed.as_slice()))?;
        Ok(raw)
    }

    /// Retrieve a blob as UTF-8 text.
    pub fn get_blob_string(&self, sha256: &str) -> Result<String, StorageError> {
        let bytes = self.get_blob(sha256)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Upsert a session record.
    pub fn upsert_session(&self, session: &SessionSummary) -> Result<(), StorageError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO sessions (id, client_name, workspace_path, started_at, updated_at, total_cost_usd, turn_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
               client_name = CASE WHEN excluded.client_name != 'unknown' THEN excluded.client_name ELSE sessions.client_name END,
               workspace_path = COALESCE(excluded.workspace_path, sessions.workspace_path),
               updated_at = MAX(sessions.updated_at, excluded.updated_at)",
            params![
                session.id,
                session.client_name,
                session.workspace_path,
                session.started_at_ms,
                session.updated_at_ms,
                session.total_cost_usd,
                session.turn_count as i64,
            ],
        )?;
        Ok(())
    }

    /// Persist a completed `UnifiedTurn` into the hot `turns` table and cold Zstd `blobs` store,
    /// and update the parent session's cost/turn counters.
    pub fn save_turn(&self, turn: &UnifiedTurn) -> Result<(TurnSummary, SessionSummary), StorageError> {
        let serialized_turn = serde_json::to_vec(turn)?;
        let turn_blob_hash = self.put_blob(&serialized_turn)?;

        let preview = build_turn_preview(turn);
        let culprit_idx = find_culprit_message_index(turn);

        let conn = self.conn.lock().unwrap();
        // Ensure session exists
        conn.execute(
            "INSERT OR IGNORE INTO sessions (id, client_name, workspace_path, started_at, updated_at, total_cost_usd, turn_count)
             VALUES (?1, ?2, ?3, ?4, ?4, 0.0, 0)",
            params![
                turn.session_id,
                turn.client_name,
                turn.workspace_path,
                turn.created_at_ms,
            ],
        )?;

        let security_alert_count = turn.security_findings.len() as u32;

        conn.execute(
            "INSERT OR REPLACE INTO turns (
                id, session_id, parent_turn_id, is_replay, context_compacted,
                provider, model, ttft_ms, total_ms, tps,
                tools_schema_tokens, system_tokens,
                input_tokens, cached_input_tokens, cache_write_tokens, output_tokens, reasoning_tokens,
                cost_usd, prefix_hash, end_hash, status_code, has_error, error_message,
                preview, culprit_message_index, created_at,
                turn_blob_hash, raw_request_blob_hash, raw_response_blob_hash, security_alert_count
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9, ?10,
                ?11, ?12,
                ?13, ?14, ?15, ?16, ?17,
                ?18, ?19, ?20, ?21, ?22, ?23,
                ?24, ?25, ?26,
                ?27, ?28, ?29, ?30
            )",
            params![
                turn.id,
                turn.session_id,
                turn.parent_turn_id,
                turn.is_replay as i32,
                turn.context_compacted as i32,
                turn.provider.as_str(),
                turn.model,
                turn.timing.ttft_ms as i64,
                turn.timing.total_ms as i64,
                turn.timing.tps,
                turn.tools_schema_tokens as i64,
                turn.system_tokens as i64,
                turn.usage.input_tokens as i64,
                turn.usage.cached_input_tokens as i64,
                turn.usage.cache_write_tokens as i64,
                turn.usage.output_tokens as i64,
                turn.usage.reasoning_tokens as i64,
                turn.cost_usd,
                turn.prefix_hash,
                turn.end_hash,
                turn.status_code as i64,
                turn.has_error as i32,
                turn.error_message,
                preview,
                culprit_idx.map(|i| i as i64),
                turn.created_at_ms,
                turn_blob_hash,
                turn.raw_request_blob_hash,
                turn.raw_response_blob_hash,
                security_alert_count as i64,
            ],
        )?;

        // Recompute session totals accurately
        conn.execute(
            "UPDATE sessions SET
                updated_at = MAX(updated_at, ?2),
                total_cost_usd = (SELECT COALESCE(SUM(cost_usd), 0.0) FROM turns WHERE session_id = ?1),
                turn_count = (SELECT COUNT(*) FROM turns WHERE session_id = ?1)
             WHERE id = ?1",
            params![turn.session_id, turn.created_at_ms],
        )?;

        let parent_input_tokens: Option<u32> = if let Some(pid) = &turn.parent_turn_id {
            conn.query_row(
                "SELECT input_tokens FROM turns WHERE id = ?1",
                params![pid],
                |r| r.get::<_, i64>(0).map(|v| v as u32),
            )
            .optional()?
        } else {
            None
        };

        let token_spike = detect_token_spike(parent_input_tokens, turn.usage.input_tokens);

        let session: SessionSummary = conn.query_row(
            "SELECT s.id, s.client_name, s.workspace_path, s.started_at, s.updated_at,
                    s.total_cost_usd, s.turn_count,
                    (SELECT COUNT(*) FROM mcp_events m WHERE m.session_id = s.id)
             FROM sessions s WHERE s.id = ?1",
            params![turn.session_id],
            |r| {
                Ok(SessionSummary {
                    id: r.get(0)?,
                    client_name: r.get(1)?,
                    workspace_path: r.get(2)?,
                    started_at_ms: r.get(3)?,
                    updated_at_ms: r.get(4)?,
                    total_cost_usd: r.get(5)?,
                    turn_count: r.get::<_, i64>(6)? as u32,
                    mcp_event_count: r.get::<_, i64>(7)? as u32,
                })
            },
        )?;

        let summary = TurnSummary {
            id: turn.id.clone(),
            session_id: turn.session_id.clone(),
            parent_turn_id: turn.parent_turn_id.clone(),
            is_replay: turn.is_replay,
            context_compacted: turn.context_compacted,
            provider: turn.provider,
            model: turn.model.clone(),
            ttft_ms: turn.timing.ttft_ms,
            total_ms: turn.timing.total_ms,
            tps: turn.timing.tps,
            tools_schema_tokens: turn.tools_schema_tokens,
            system_tokens: turn.system_tokens,
            usage: turn.usage,
            cost_usd: turn.cost_usd,
            status_code: turn.status_code,
            has_error: turn.has_error,
            created_at_ms: turn.created_at_ms,
            preview,
            token_spike,
            culprit_message_index: culprit_idx,
            is_streaming: false,
            security_alert_count,
        };

        Ok((summary, session))
    }

    /// Save an MCP or ACP event (optionally compressing raw payload into `blobs`).
    pub fn save_mcp_event(&self, event: &mut McpEvent, raw_json: Option<&str>) -> Result<(), StorageError> {
        if let Some(raw) = raw_json {
            let hash = self.put_blob(raw.as_bytes())?;
            event.raw_blob_hash = Some(hash.clone());
            event.truncated = maybe_truncate_field(raw, UI_TRUNCATE_THRESHOLD_BYTES, hash);
            if event.preview.is_none() {
                event.preview = Some(glint_protocol::truncate_utf8_preview(raw, 240));
            }
        }

        let conn = self.conn.lock().unwrap();
        // Ensure session exists for MCP/ACP-only sessions (e.g. Claude Desktop MCP or Zed ACP debugging)
        conn.execute(
            "INSERT OR IGNORE INTO sessions (id, client_name, workspace_path, started_at, updated_at, total_cost_usd, turn_count)
             VALUES (?1, ?2, NULL, ?3, ?3, 0.0, 0)",
            params![event.session_id, event.client_name, event.timestamp_ms],
        )?;

        conn.execute(
            "INSERT OR REPLACE INTO mcp_events (
                id, session_id, linked_turn_id, client_name, server_name, direction,
                method, tool_name, rpc_id, duration_ms, payload_bytes, is_error,
                timestamp_ms, raw_blob_hash, preview,
                protocol, traceparent, mcp_protocol_version, result_type, task_id, ui_resource_uri
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6,
                ?7, ?8, ?9, ?10, ?11, ?12,
                ?13, ?14, ?15,
                ?16, ?17, ?18, ?19, ?20, ?21
            )",
            params![
                event.id,
                event.session_id,
                event.linked_turn_id,
                event.client_name,
                event.server_name,
                event.direction.as_str(),
                event.method,
                event.tool_name,
                event.rpc_id,
                event.duration_ms.map(|d| d as i64),
                event.payload_bytes as i64,
                event.is_error as i32,
                event.timestamp_ms,
                event.raw_blob_hash,
                event.preview,
                event.protocol.as_str(),
                event.traceparent,
                event.mcp_protocol_version,
                event.result_type,
                event.task_id,
                event.ui_resource_uri,
            ],
        )?;

        conn.execute(
            "UPDATE sessions SET updated_at = MAX(updated_at, ?2) WHERE id = ?1",
            params![event.session_id, event.timestamp_ms],
        )?;
        Ok(())
    }

    /// Save an Agent2Agent (A2A v1.0) event and optionally store its raw JSON payload in `blobs`.
    pub fn save_a2a_event(
        &self,
        event: &mut A2aEvent,
        raw_json: Option<&str>,
    ) -> Result<(), StorageError> {
        if let Some(raw) = raw_json {
            let hash = self.put_blob(raw.as_bytes())?;
            event.raw_blob_hash = Some(hash);
            if event.preview.is_none() {
                event.preview = Some(glint_protocol::truncate_utf8_preview(raw, 240));
            }
        }
        let conn = self.conn.lock().unwrap();
        let client_label = event.agent_name.as_deref().unwrap_or("a2a-agent");
        conn.execute(
            "INSERT OR IGNORE INTO sessions (id, client_name, workspace_path, started_at, updated_at, total_cost_usd, turn_count)
             VALUES (?1, ?2, NULL, ?3, ?3, 0.0, 0)",
            params![event.session_id, client_label, event.timestamp_ms],
        )?;
        conn.execute(
            "INSERT OR REPLACE INTO a2a_events (
                id, session_id, linked_turn_id, remote_agent_url, agent_name, a2a_version,
                operation, task_id, task_state, has_signed_card, artifact_count,
                duration_ms, payload_bytes, is_error, timestamp_ms, preview, raw_blob_hash
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6,
                ?7, ?8, ?9, ?10, ?11,
                ?12, ?13, ?14, ?15, ?16, ?17
            )",
            params![
                event.id,
                event.session_id,
                event.linked_turn_id,
                event.remote_agent_url,
                event.agent_name,
                event.a2a_version,
                event.operation,
                event.task_id,
                event.task_state.as_str(),
                event.has_signed_card as i32,
                event.artifact_count as i64,
                event.duration_ms.map(|d| d as i64),
                event.payload_bytes as i64,
                event.is_error as i32,
                event.timestamp_ms,
                event.preview,
                event.raw_blob_hash,
            ],
        )?;
        conn.execute(
            "UPDATE sessions SET updated_at = MAX(updated_at, ?2) WHERE id = ?1",
            params![event.session_id, event.timestamp_ms],
        )?;
        Ok(())
    }

    /// Save an AG-UI / A2UI frontend protocol event.
    pub fn save_ag_ui_event(&self, event: &AgUiEvent) -> Result<(), StorageError> {
        let payload_str = event
            .payload_json
            .as_ref()
            .and_then(|v| serde_json::to_string(v).ok());
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO sessions (id, client_name, workspace_path, started_at, updated_at, total_cost_usd, turn_count)
             VALUES (?1, 'ag-ui', NULL, ?2, ?2, 0.0, 0)",
            params![event.session_id, event.timestamp_ms],
        )?;
        conn.execute(
            "INSERT OR REPLACE INTO ag_ui_events (
                id, session_id, run_id, thread_id, event_type, is_a2ui, is_interrupt,
                patch_ops_count, timestamp_ms, payload_bytes, preview, payload_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                event.id,
                event.session_id,
                event.run_id,
                event.thread_id,
                event.event_type,
                event.is_a2ui as i32,
                event.is_interrupt as i32,
                event.patch_ops_count as i64,
                event.timestamp_ms,
                event.payload_bytes as i64,
                event.preview,
                payload_str,
            ],
        )?;
        conn.execute(
            "UPDATE sessions SET updated_at = MAX(updated_at, ?2) WHERE id = ?1",
            params![event.session_id, event.timestamp_ms],
        )?;
        Ok(())
    }

    /// Correlate an incoming MCP/A2A event using W3C `traceparent` (`00-<trace_id>-<span_id>-<flags>`).
    /// Matches either a prior MCP event with the same trace ID or a recent turn carrying the same trace ID.
    pub fn find_turn_by_traceparent(
        &self,
        traceparent: &str,
    ) -> Result<Option<(String, Option<String>)>, StorageError> {
        let trace_id = traceparent.split('-').nth(1).unwrap_or(traceparent);
        if trace_id.len() < 8 {
            return Ok(None);
        }
        let pattern = format!("%{trace_id}%");
        let conn = self.conn.lock().unwrap();
        let via_mcp: Option<(String, Option<String>)> = conn
            .query_row(
                "SELECT session_id, linked_turn_id
                 FROM mcp_events
                 WHERE traceparent LIKE ?1
                 ORDER BY timestamp_ms DESC LIMIT 1",
                params![pattern],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if via_mcp.is_some() {
            return Ok(via_mcp);
        }
        // Check recent turn blobs (limit 30 to stay O(1)-fast) for matching traceparent header
        let mut stmt = conn.prepare(
            "SELECT session_id, id, turn_blob_hash FROM turns ORDER BY created_at DESC LIMIT 30",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        let candidates: Vec<(String, String, String)> = rows.filter_map(|r| r.ok()).collect();
        drop(stmt);
        drop(conn);

        for (sid, tid, hash) in candidates {
            if let Ok(text) = self.get_blob_string(&hash) {
                if text.contains(trace_id) {
                    return Ok(Some((sid, Some(tid))));
                }
            }
        }
        Ok(None)
    }

    /// Save a lifecycle HookEvent from `glint-hook`.
    pub fn save_hook_event(&self, event: &HookEvent) -> Result<(), StorageError> {
        let payload_bytes = serde_json::to_vec(&event.payload)?;
        let hash = self.put_blob(&payload_bytes)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO hook_events (
                id, session_id, client_name, event_type, workspace_path,
                tool_name, tool_call_id, timestamp_ms, payload_blob_hash
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                event.id,
                event.session_id,
                event.client,
                event.event_type.as_str(),
                event.workspace_path,
                event.tool_name,
                event.tool_call_id,
                event.ts_ms,
                hash,
            ],
        )?;
        Ok(())
    }

    /// Find the most recent active session/turn within a time window for MCP/Hook correlation.
    pub fn find_recent_turn_for_client(
        &self,
        client_name: &str,
        window_ms: i64,
        now_ms: i64,
    ) -> Result<Option<(String, String)>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let cutoff = now_ms - window_ms;
        // Prefer matching client_name, fallback to any recent turn
        let exact: Option<(String, String)> = conn
            .query_row(
                "SELECT t.session_id, t.id
                 FROM turns t JOIN sessions s ON s.id = t.session_id
                 WHERE s.client_name = ?1 AND t.created_at >= ?2
                 ORDER BY t.created_at DESC LIMIT 1",
                params![client_name, cutoff],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if exact.is_some() {
            return Ok(exact);
        }
        let any: Option<(String, String)> = conn
            .query_row(
                "SELECT session_id, id FROM turns WHERE created_at >= ?1 ORDER BY created_at DESC LIMIT 1",
                params![cutoff],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(any)
    }

    /// List sessions ordered by most recent update.
    /// Optional `max_age_hours` filters to sessions updated within the last N hours; `limit` caps row count.
    pub fn list_sessions(
        &self,
        max_age_hours: Option<u64>,
        limit: usize,
    ) -> Result<Vec<SessionSummary>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let effective_limit = limit.clamp(1, 5000) as i64;
        let sql = if max_age_hours.is_some() {
            "SELECT s.id, s.client_name, s.workspace_path, s.started_at, s.updated_at,
                    s.total_cost_usd, s.turn_count,
                    (SELECT COUNT(*) FROM mcp_events m WHERE m.session_id = s.id)
             FROM sessions s
             WHERE s.updated_at >= ?1
             ORDER BY s.updated_at DESC
             LIMIT ?2"
        } else {
            "SELECT s.id, s.client_name, s.workspace_path, s.started_at, s.updated_at,
                    s.total_cost_usd, s.turn_count,
                    (SELECT COUNT(*) FROM mcp_events m WHERE m.session_id = s.id)
             FROM sessions s
             ORDER BY s.updated_at DESC
             LIMIT ?1"
        };
        let mut stmt = conn.prepare(sql)?;
        let mut rows = if let Some(hours) = max_age_hours {
            let cutoff = chrono::Utc::now().timestamp_millis() - (hours as i64) * 3_600_000;
            stmt.query(params![cutoff, effective_limit])?
        } else {
            stmt.query(params![effective_limit])?
        };
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(SessionSummary {
                id: r.get(0)?,
                client_name: r.get(1)?,
                workspace_path: r.get(2)?,
                started_at_ms: r.get(3)?,
                updated_at_ms: r.get(4)?,
                total_cost_usd: r.get(5)?,
                turn_count: r.get::<_, i64>(6)? as u32,
                mcp_event_count: r.get::<_, i64>(7)? as u32,
            });
        }
        Ok(out)
    }

    /// List turn summaries for a session in chronological order with spike flags computed.
    pub fn list_session_turns(&self, session_id: &str) -> Result<Vec<TurnSummary>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, parent_turn_id, is_replay, context_compacted,
                    provider, model, ttft_ms, total_ms, tps,
                    tools_schema_tokens, system_tokens,
                    input_tokens, cached_input_tokens, cache_write_tokens, output_tokens, reasoning_tokens,
                    cost_usd, status_code, has_error, created_at, preview, culprit_message_index,
                    security_alert_count
             FROM turns
             WHERE session_id = ?1
             ORDER BY created_at ASC",
        )?;
        let mut rows = stmt.query(params![session_id])?;
        let mut out = Vec::new();
        let mut input_by_id = std::collections::HashMap::<String, u32>::new();
        while let Some(r) = rows.next()? {
            let id: String = r.get(0)?;
            let parent_turn_id: Option<String> = r.get(2)?;
            let provider_str: String = r.get(5)?;
            let provider = provider_str.parse::<Provider>().unwrap_or(Provider::OpenAI);
            let input_tokens = r.get::<_, i64>(12)? as u32;
            let parent_in = parent_turn_id
                .as_ref()
                .and_then(|pid| input_by_id.get(pid).copied());
            let token_spike = detect_token_spike(parent_in, input_tokens);
            input_by_id.insert(id.clone(), input_tokens);

            out.push(TurnSummary {
                id,
                session_id: r.get(1)?,
                parent_turn_id,
                is_replay: r.get::<_, i32>(3)? != 0,
                context_compacted: r.get::<_, i32>(4)? != 0,
                provider,
                model: r.get(6)?,
                ttft_ms: r.get::<_, i64>(7)? as u64,
                total_ms: r.get::<_, i64>(8)? as u64,
                tps: r.get(9)?,
                tools_schema_tokens: r.get::<_, i64>(10)? as u32,
                system_tokens: r.get::<_, i64>(11)? as u32,
                usage: UnifiedUsage {
                    input_tokens,
                    cached_input_tokens: r.get::<_, i64>(13)? as u32,
                    cache_write_tokens: r.get::<_, i64>(14)? as u32,
                    output_tokens: r.get::<_, i64>(15)? as u32,
                    reasoning_tokens: r.get::<_, i64>(16)? as u32,
                },
                cost_usd: r.get(17)?,
                status_code: r.get::<_, i64>(18)? as u16,
                has_error: r.get::<_, i32>(19)? != 0,
                created_at_ms: r.get(20)?,
                preview: r.get(21)?,
                token_spike,
                culprit_message_index: r.get::<_, Option<i64>>(22)?.map(|i| i as usize),
                is_streaming: false,
                security_alert_count: r.get::<_, i64>(23).unwrap_or(0) as u32,
            });
        }
        Ok(out)
    }

    /// List MCP / ACP events for a session.
    pub fn list_session_mcp_events(&self, session_id: &str) -> Result<Vec<McpEvent>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, linked_turn_id, client_name, server_name, direction,
                    method, tool_name, rpc_id, duration_ms, payload_bytes, is_error,
                    timestamp_ms, raw_blob_hash, preview,
                    protocol, traceparent, mcp_protocol_version, result_type, task_id, ui_resource_uri
             FROM mcp_events
             WHERE session_id = ?1
             ORDER BY timestamp_ms ASC",
        )?;
        let mut rows = stmt.query(params![session_id])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let dir_str: String = r.get(5)?;
            let direction = if dir_str == "server_to_client" {
                TapDirection::ServerToClient
            } else {
                TapDirection::ClientToServer
            };
            let payload_bytes = r.get::<_, i64>(10)? as usize;
            let raw_blob_hash: Option<String> = r.get(13)?;
            let preview: Option<String> = r.get(14)?;
            let proto_str: String = r.get(15).unwrap_or_else(|_| "mcp".into());
            let protocol = if proto_str == "acp" {
                TapProtocol::Acp
            } else {
                TapProtocol::Mcp
            };
            let truncated = if payload_bytes > UI_TRUNCATE_THRESHOLD_BYTES {
                raw_blob_hash.as_ref().map(|h| glint_protocol::TruncatedField {
                    is_truncated: true,
                    preview: preview.clone().unwrap_or_default(),
                    byte_size: payload_bytes,
                    estimated_tokens: (payload_bytes as f64 / 3.8).ceil() as u32,
                    blob_hash: h.clone(),
                })
            } else {
                None
            };
            out.push(McpEvent {
                id: r.get(0)?,
                session_id: r.get(1)?,
                linked_turn_id: r.get(2)?,
                client_name: r.get(3)?,
                server_name: r.get(4)?,
                direction,
                method: r.get(6)?,
                tool_name: r.get(7)?,
                rpc_id: r.get(8)?,
                duration_ms: r.get::<_, Option<i64>>(9)?.map(|d| d as u64),
                payload_bytes,
                is_error: r.get::<_, i32>(11)? != 0,
                timestamp_ms: r.get(12)?,
                raw_blob_hash,
                preview,
                truncated,
                protocol,
                traceparent: r.get(16)?,
                mcp_protocol_version: r.get(17)?,
                result_type: r.get(18)?,
                task_id: r.get(19)?,
                ui_resource_uri: r.get(20)?,
            });
        }
        Ok(out)
    }

    /// List A2A v1.0 horizontal multi-agent events for a session.
    pub fn list_session_a2a_events(&self, session_id: &str) -> Result<Vec<A2aEvent>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, linked_turn_id, remote_agent_url, agent_name, a2a_version,
                    operation, task_id, task_state, has_signed_card, artifact_count,
                    duration_ms, payload_bytes, is_error, timestamp_ms, preview, raw_blob_hash
             FROM a2a_events
             WHERE session_id = ?1
             ORDER BY timestamp_ms ASC",
        )?;
        let mut rows = stmt.query(params![session_id])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let state_str: String = r.get(8)?;
            out.push(A2aEvent {
                id: r.get(0)?,
                session_id: r.get(1)?,
                linked_turn_id: r.get(2)?,
                remote_agent_url: r.get(3)?,
                agent_name: r.get(4)?,
                a2a_version: r.get(5)?,
                operation: r.get(6)?,
                task_id: r.get(7)?,
                task_state: A2aTaskState::parse_loose(&state_str),
                has_signed_card: r.get::<_, i32>(9)? != 0,
                artifact_count: r.get::<_, i64>(10)? as u32,
                duration_ms: r.get::<_, Option<i64>>(11)?.map(|d| d as u64),
                payload_bytes: r.get::<_, i64>(12)? as usize,
                is_error: r.get::<_, i32>(13)? != 0,
                timestamp_ms: r.get(14)?,
                preview: r.get(15)?,
                raw_blob_hash: r.get(16)?,
            });
        }
        Ok(out)
    }

    /// List AG-UI / A2UI events for a session.
    pub fn list_session_ag_ui_events(
        &self,
        session_id: &str,
    ) -> Result<Vec<AgUiEvent>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, session_id, run_id, thread_id, event_type, is_a2ui, is_interrupt,
                    patch_ops_count, timestamp_ms, payload_bytes, preview, payload_json
             FROM ag_ui_events
             WHERE session_id = ?1
             ORDER BY timestamp_ms ASC",
        )?;
        let mut rows = stmt.query(params![session_id])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let payload_str: Option<String> = r.get(11)?;
            let payload_json = payload_str
                .as_deref()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok());
            out.push(AgUiEvent {
                id: r.get(0)?,
                session_id: r.get(1)?,
                run_id: r.get(2)?,
                thread_id: r.get(3)?,
                event_type: r.get(4)?,
                is_a2ui: r.get::<_, i32>(5)? != 0,
                is_interrupt: r.get::<_, i32>(6)? != 0,
                patch_ops_count: r.get::<_, i64>(7)? as u32,
                timestamp_ms: r.get(8)?,
                payload_bytes: r.get::<_, i64>(9)? as usize,
                preview: r.get(10)?,
                payload_json,
            });
        }
        Ok(out)
    }

    /// List hook events for a session (or recent unattached hook events).
    pub fn list_hook_events(&self, session_id: Option<&str>) -> Result<Vec<HookEvent>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let sql = if session_id.is_some() {
            "SELECT id, session_id, client_name, event_type, workspace_path,
                    tool_name, tool_call_id, timestamp_ms
             FROM hook_events
             WHERE session_id = ?1 OR session_id IS NULL
             ORDER BY timestamp_ms DESC LIMIT 200"
        } else {
            "SELECT id, session_id, client_name, event_type, workspace_path,
                    tool_name, tool_call_id, timestamp_ms
             FROM hook_events
             ORDER BY timestamp_ms DESC LIMIT 200"
        };
        let mut stmt = conn.prepare(sql)?;
        let mut rows = if let Some(sid) = session_id {
            stmt.query(params![sid])?
        } else {
            stmt.query([])?
        };
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let et_str: String = r.get(3)?;
            let event_type = et_str
                .parse::<HookEventType>()
                .unwrap_or(HookEventType::PreToolUse);
            out.push(HookEvent {
                id: r.get(0)?,
                session_id: r.get(1)?,
                client: r.get(2)?,
                event_type,
                workspace_path: r.get(4)?,
                tool_name: r.get(5)?,
                tool_call_id: r.get(6)?,
                ts_ms: r.get(7)?,
                payload: serde_json::Value::Null,
            });
        }
        Ok(out)
    }

    /// Load a full `UnifiedTurn` by ID. When `truncate_for_ui` is true, fields exceeding 8KB are
    /// offloaded to `blobs` and replaced with `TruncatedField` envelopes (spec §5.2).
    pub fn get_turn(&self, turn_id: &str, truncate_for_ui: bool) -> Result<Option<UnifiedTurn>, StorageError> {
        let hash: Option<String> = {
            let conn = self.conn.lock().unwrap();
            conn.query_row(
                "SELECT turn_blob_hash FROM turns WHERE id = ?1",
                params![turn_id],
                |r| r.get(0),
            )
            .optional()?
        };
        let Some(hash) = hash else {
            return Ok(None);
        };
        let bytes = self.get_blob(&hash)?;
        let mut turn: UnifiedTurn = serde_json::from_slice(&bytes)?;
        if truncate_for_ui {
            self.apply_ui_truncation(&mut turn, UI_TRUNCATE_THRESHOLD_BYTES)?;
        }
        Ok(Some(turn))
    }

    /// Apply protocol-level 8KB truncation to a `UnifiedTurn` so large fields never freeze IPC/UI (spec §5.2).
    pub fn apply_ui_truncation(
        &self,
        turn: &mut UnifiedTurn,
        threshold: usize,
    ) -> Result<(), StorageError> {
        for block in &mut turn.system_blocks {
            self.truncate_block(block, threshold)?;
        }
        for msg in &mut turn.input_messages {
            for block in &mut msg.blocks {
                self.truncate_block(block, threshold)?;
            }
        }
        for block in &mut turn.output_message.blocks {
            self.truncate_block(block, threshold)?;
        }
        Ok(())
    }

    fn truncate_block(
        &self,
        block: &mut ContentBlock,
        threshold: usize,
    ) -> Result<(), StorageError> {
        match block {
            ContentBlock::Text {
                text, truncated, ..
            } => {
                if text.len() > threshold {
                    let hash = self.put_blob(text.as_bytes())?;
                    let tf = maybe_truncate_field(text, threshold, hash);
                    if let Some(t) = tf {
                        *text = t.preview.clone();
                        *truncated = Some(t);
                    }
                }
            }
            ContentBlock::Thinking {
                thinking,
                truncated,
                ..
            } => {
                if thinking.len() > threshold {
                    let hash = self.put_blob(thinking.as_bytes())?;
                    let tf = maybe_truncate_field(thinking, threshold, hash);
                    if let Some(t) = tf {
                        *thinking = t.preview.clone();
                        *truncated = Some(t);
                    }
                }
            }
            ContentBlock::ToolResult {
                content, truncated, ..
            } => {
                if content.len() > threshold {
                    let hash = self.put_blob(content.as_bytes())?;
                    let tf = maybe_truncate_field(content, threshold, hash);
                    if let Some(t) = tf {
                        *content = t.preview.clone();
                        *truncated = Some(t);
                    }
                }
            }
            ContentBlock::Image {
                data,
                byte_size,
                blob_hash,
                ..
            } => {
                if data.len() > threshold {
                    *byte_size = data.len();
                    let hash = self.put_blob(data.as_bytes())?;
                    *data = glint_protocol::truncate_utf8_preview(data, 256);
                    *blob_hash = Some(hash);
                }
            }
            ContentBlock::ToolCall { .. } => {}
        }
        Ok(())
    }

    /// Search turns across model, provider, preview, or ID.
    pub fn search_turns(&self, query: &str, limit: usize) -> Result<Vec<TurnSummary>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let pattern = format!("%{}%", query.to_ascii_lowercase());
        let mut stmt = conn.prepare(
            "SELECT id, session_id, parent_turn_id, is_replay, context_compacted,
                    provider, model, ttft_ms, total_ms, tps,
                    tools_schema_tokens, system_tokens,
                    input_tokens, cached_input_tokens, cache_write_tokens, output_tokens, reasoning_tokens,
                    cost_usd, status_code, has_error, created_at, preview, culprit_message_index,
                    security_alert_count
             FROM turns
             WHERE LOWER(model) LIKE ?1 OR LOWER(provider) LIKE ?1
                OR LOWER(preview) LIKE ?1 OR LOWER(id) LIKE ?1
             ORDER BY created_at DESC
             LIMIT ?2",
        )?;
        let mut rows = stmt.query(params![pattern, limit as i64])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let provider_str: String = r.get(5)?;
            let provider = provider_str.parse::<Provider>().unwrap_or(Provider::OpenAI);
            out.push(TurnSummary {
                id: r.get(0)?,
                session_id: r.get(1)?,
                parent_turn_id: r.get(2)?,
                is_replay: r.get::<_, i32>(3)? != 0,
                context_compacted: r.get::<_, i32>(4)? != 0,
                provider,
                model: r.get(6)?,
                ttft_ms: r.get::<_, i64>(7)? as u64,
                total_ms: r.get::<_, i64>(8)? as u64,
                tps: r.get(9)?,
                tools_schema_tokens: r.get::<_, i64>(10)? as u32,
                system_tokens: r.get::<_, i64>(11)? as u32,
                usage: UnifiedUsage {
                    input_tokens: r.get::<_, i64>(12)? as u32,
                    cached_input_tokens: r.get::<_, i64>(13)? as u32,
                    cache_write_tokens: r.get::<_, i64>(14)? as u32,
                    output_tokens: r.get::<_, i64>(15)? as u32,
                    reasoning_tokens: r.get::<_, i64>(16)? as u32,
                },
                cost_usd: r.get(17)?,
                status_code: r.get::<_, i64>(18)? as u16,
                has_error: r.get::<_, i32>(19)? != 0,
                created_at_ms: r.get(20)?,
                preview: r.get(21)?,
                token_spike: false,
                culprit_message_index: r.get::<_, Option<i64>>(22)?.map(|i| i as usize),
                is_streaming: false,
                security_alert_count: r.get::<_, i64>(23).unwrap_or(0) as u32,
            });
        }
        Ok(out)
    }

    /// Return recent `(end_hash, turn_id, session_id, created_at)` tuples to hydrate `TreeIndex` on startup.
    pub fn recent_end_hashes(&self, limit: usize) -> Result<Vec<(String, String, String, i64)>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT end_hash, id, session_id, created_at
             FROM turns
             WHERE end_hash IS NOT NULL
             ORDER BY created_at DESC
             LIMIT ?1",
        )?;
        let mut rows = stmt.query(params![limit as i64])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?));
        }
        Ok(out)
    }

    /// Total USD cost incurred today (UTC midnight -> now) for top toolbar & system tray (spec §5.3).
    pub fn today_cost_usd(&self) -> Result<f64, StorageError> {
        let now = chrono::Utc::now();
        let start_of_day = now
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis();
        let conn = self.conn.lock().unwrap();
        let cost: f64 = conn.query_row(
            "SELECT COALESCE(SUM(cost_usd), 0.0) FROM turns WHERE created_at >= ?1",
            params![start_of_day],
            |r| r.get(0),
        )?;
        Ok(cost)
    }

    /// Persist an upstream relay route (e.g. preserving user's 3rd-party `ANTHROPIC_BASE_URL` on takeover).
    pub fn save_upstream_route(
        &self,
        route_key: &str,
        target_base_url: &str,
        client_name: &str,
    ) -> Result<(), StorageError> {
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        conn.execute(
            "INSERT OR REPLACE INTO upstream_routes (route_key, target_base_url, client_name, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![route_key, target_base_url, client_name, now],
        )?;
        Ok(())
    }

    pub fn list_upstream_routes(&self) -> Result<Vec<UpstreamRouteRecord>, StorageError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT route_key, target_base_url, client_name FROM upstream_routes ORDER BY created_at ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(UpstreamRouteRecord {
                route_key: r.get(0)?,
                target_base_url: r.get(1)?,
                client_name: r.get(2)?,
            });
        }
        Ok(out)
    }

    /// Get / set persisted JSON settings.
    pub fn get_setting(&self, key: &str) -> Result<Option<String>, StorageError> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT value FROM settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()
        .map_err(Into::into)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<(), StorageError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO settings (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }

    /// Storage compression & disk usage statistics.
    pub fn stats(&self) -> Result<StorageStats, StorageError> {
        let conn = self.conn.lock().unwrap();
        let session_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))?;
        let turn_count: i64 = conn.query_row("SELECT COUNT(*) FROM turns", [], |r| r.get(0))?;
        let mcp_event_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM mcp_events", [], |r| r.get(0))?;
        let (blob_count, total_raw_bytes, total_compressed_bytes): (i64, i64, i64) = conn
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(raw_bytes), 0), COALESCE(SUM(LENGTH(compressed_data)), 0) FROM blobs",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
        let compression_ratio = if total_raw_bytes > 0 {
            1.0 - (total_compressed_bytes as f64 / total_raw_bytes as f64)
        } else {
            0.0
        };
        let db_file_bytes = self
            .db_path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .unwrap_or(total_compressed_bytes as u64);

        Ok(StorageStats {
            session_count: session_count as u64,
            turn_count: turn_count as u64,
            mcp_event_count: mcp_event_count as u64,
            blob_count: blob_count as u64,
            total_raw_bytes: total_raw_bytes as u64,
            total_compressed_bytes: total_compressed_bytes as u64,
            compression_ratio,
            db_file_bytes,
        })
    }

    /// Built-in automatic retention & disk cap cleanup (spec §7: default 30 days or 2GB).
    pub fn enforce_retention_policy(
        &self,
        max_days: u32,
        max_bytes: u64,
    ) -> Result<CleanupReport, StorageError> {
        let cutoff = chrono::Utc::now().timestamp_millis()
            - (max_days as i64) * 24 * 60 * 60 * 1000;
        let conn = self.conn.lock().unwrap();

        let mut deleted_turns = conn.execute(
            "DELETE FROM turns WHERE created_at < ?1",
            params![cutoff],
        )?;
        conn.execute(
            "DELETE FROM mcp_events WHERE timestamp_ms < ?1",
            params![cutoff],
        )?;
        conn.execute(
            "DELETE FROM hook_events WHERE timestamp_ms < ?1",
            params![cutoff],
        )?;
        conn.execute(
            "DELETE FROM a2a_events WHERE timestamp_ms < ?1",
            params![cutoff],
        )?;
        conn.execute(
            "DELETE FROM ag_ui_events WHERE timestamp_ms < ?1",
            params![cutoff],
        )?;
        let mut deleted_sessions = conn.execute(
            "DELETE FROM sessions WHERE updated_at < ?1
             AND NOT EXISTS (SELECT 1 FROM turns t WHERE t.session_id = sessions.id)",
            params![cutoff],
        )?;

        // If compressed blob size still exceeds max_bytes, prune oldest sessions until under budget
        loop {
            let total_compressed: i64 = conn.query_row(
                "SELECT COALESCE(SUM(LENGTH(compressed_data)), 0) FROM blobs",
                [],
                |r| r.get(0),
            )?;
            if (total_compressed as u64) <= max_bytes {
                break;
            }
            let oldest_session: Option<String> = conn
                .query_row(
                    "SELECT id FROM sessions ORDER BY updated_at ASC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(sid) = oldest_session else {
                break;
            };
            deleted_turns += conn.execute("DELETE FROM turns WHERE session_id = ?1", params![sid])?;
            conn.execute("DELETE FROM mcp_events WHERE session_id = ?1", params![sid])?;
            conn.execute("DELETE FROM a2a_events WHERE session_id = ?1", params![sid])?;
            conn.execute("DELETE FROM ag_ui_events WHERE session_id = ?1", params![sid])?;
            deleted_sessions += conn.execute("DELETE FROM sessions WHERE id = ?1", params![sid])?;
            // Clean orphaned blobs inside loop so byte check updates
            prune_orphan_blobs(&conn)?;
        }

        let deleted_blobs = prune_orphan_blobs(&conn)?;
        Ok(CleanupReport {
            deleted_turns,
            deleted_sessions,
            deleted_blobs,
        })
    }
}

fn prune_orphan_blobs(conn: &Connection) -> Result<usize, StorageError> {
    let n = conn.execute(
        "DELETE FROM blobs
         WHERE sha256 NOT IN (
             SELECT turn_blob_hash FROM turns
             UNION SELECT raw_request_blob_hash FROM turns WHERE raw_request_blob_hash IS NOT NULL
             UNION SELECT raw_response_blob_hash FROM turns WHERE raw_response_blob_hash IS NOT NULL
             UNION SELECT raw_blob_hash FROM mcp_events WHERE raw_blob_hash IS NOT NULL
             UNION SELECT payload_blob_hash FROM hook_events WHERE payload_blob_hash IS NOT NULL
             UNION SELECT raw_blob_hash FROM a2a_events WHERE raw_blob_hash IS NOT NULL
         )
         AND created_at < ?1",
        // Keep blobs created in the last 10 minutes (e.g. truncated UI sub-field blobs for active turns)
        params![chrono::Utc::now().timestamp_millis() - 10 * 60 * 1000],
    )?;
    Ok(n)
}

fn build_turn_preview(turn: &UnifiedTurn) -> String {
    if let Some(last_user) = turn
        .input_messages
        .iter()
        .rev()
        .find(|m| m.role == glint_protocol::Role::User)
    {
        let text = last_user.combined_text();
        if !text.trim().is_empty() {
            return glint_protocol::truncate_utf8_preview(text.trim(), 96);
        }
        // Or mention tool result if user message carried tool results
        for b in &last_user.blocks {
            if let ContentBlock::ToolResult { name, .. } = b {
                return format!("Tool result: {}", name.as_deref().unwrap_or("tool"));
            }
        }
    }
    if let Some(last) = turn.input_messages.last() {
        for b in &last.blocks {
            if let ContentBlock::ToolResult { name, .. } = b {
                return format!("Tool result: {}", name.as_deref().unwrap_or("tool"));
            }
        }
    }
    let out = turn.output_message.combined_text();
    if !out.trim().is_empty() {
        return glint_protocol::truncate_utf8_preview(out.trim(), 96);
    }
    format!("{} ({})", turn.model, turn.provider.as_str())
}

/// Find the input message index contributing the largest byte payload (for ECharts spike -> culprit card linkage).
fn find_culprit_message_index(turn: &UnifiedTurn) -> Option<usize> {
    turn.input_messages
        .iter()
        .enumerate()
        .max_by_key(|(_, m)| m.blocks.iter().map(|b| b.approx_byte_len()).sum::<usize>())
        .map(|(idx, _)| idx)
}

fn detect_token_spike(parent_input: Option<u32>, current_input: u32) -> bool {
    match parent_input {
        Some(prev) if prev > 0 => {
            let delta = current_input.saturating_sub(prev);
            delta >= 4_000 || (delta as f64 / prev as f64) >= 0.45
        }
        _ => current_input >= 30_000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glint_protocol::{Role, UnifiedMessage};

    #[test]
    fn test_blob_zstd_deduplication_and_8kb_ui_truncation() {
        let storage = GlintStorage::open_in_memory().unwrap();
        let huge_html = "<div>".repeat(4000); // 20 KB
        assert!(huge_html.len() > UI_TRUNCATE_THRESHOLD_BYTES);

        let h1 = storage.put_blob(huge_html.as_bytes()).unwrap();
        let h2 = storage.put_blob(huge_html.as_bytes()).unwrap();
        assert_eq!(h1, h2);

        let stats = storage.stats().unwrap();
        assert_eq!(stats.blob_count, 1);
        assert!(
            stats.compression_ratio > 0.9,
            "zstd should compress repetitive HTML heavily"
        );

        let mut turn = UnifiedTurn::new(Provider::Anthropic, "claude-3-7-sonnet");
        turn.session_id = "sess-1".into();
        turn.input_messages = vec![UnifiedMessage::new(
            Role::User,
            vec![ContentBlock::ToolResult {
                tool_call_id: "tc_1".into(),
                name: Some("fetch_page".into()),
                content: huge_html.clone(),
                is_error: false,
                cache_control: None,
                truncated: None,
            }],
        )];

        storage.save_turn(&turn).unwrap();

        let ui_turn = storage.get_turn(&turn.id, true).unwrap().unwrap();
        match &ui_turn.input_messages[0].blocks[0] {
            ContentBlock::ToolResult {
                content, truncated, ..
            } => {
                assert!(content.len() <= 1100);
                let tf = truncated.as_ref().expect("should be truncated for UI");
                assert!(tf.is_truncated);
                assert_eq!(tf.byte_size, huge_html.len());
                let restored = storage.get_blob_string(&tf.blob_hash).unwrap();
                assert_eq!(restored, huge_html);
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[test]
    fn test_v2_mcp_acp_a2a_agui_storage_roundtrip() {
        let storage = GlintStorage::open_in_memory().unwrap();
        let now = chrono::Utc::now().timestamp_millis();

        let mut mcp = McpEvent {
            id: "mcp-1".into(),
            session_id: "sess-v2".into(),
            linked_turn_id: Some("turn-1".into()),
            client_name: "claude-code".into(),
            server_name: "analytics".into(),
            direction: TapDirection::ServerToClient,
            method: "tools/call (response)".into(),
            tool_name: Some("render_chart".into()),
            rpc_id: Some("9".into()),
            duration_ms: Some(120),
            payload_bytes: 512,
            is_error: false,
            timestamp_ms: now,
            raw_blob_hash: None,
            preview: None,
            truncated: None,
            protocol: TapProtocol::Mcp,
            traceparent: Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".into()),
            mcp_protocol_version: Some("2026-07-28".into()),
            result_type: Some("input_required".into()),
            task_id: Some("task-42".into()),
            ui_resource_uri: Some("ui://analytics/chart-view".into()),
        };
        storage
            .save_mcp_event(&mut mcp, Some(r#"{"resultType":"input_required"}"#))
            .unwrap();

        let loaded_mcp = storage.list_session_mcp_events("sess-v2").unwrap();
        assert_eq!(loaded_mcp.len(), 1);
        assert_eq!(loaded_mcp[0].mcp_protocol_version.as_deref(), Some("2026-07-28"));
        assert_eq!(loaded_mcp[0].result_type.as_deref(), Some("input_required"));
        assert_eq!(loaded_mcp[0].task_id.as_deref(), Some("task-42"));
        assert_eq!(
            loaded_mcp[0].ui_resource_uri.as_deref(),
            Some("ui://analytics/chart-view")
        );

        let stitched = storage
            .find_turn_by_traceparent("00-4bf92f3577b34da6a3ce929d0e0e4736-1111111111111111-01")
            .unwrap();
        assert_eq!(stitched, Some(("sess-v2".into(), Some("turn-1".into()))));

        let mut a2a = A2aEvent {
            id: "a2a-1".into(),
            session_id: "sess-v2".into(),
            linked_turn_id: Some("turn-1".into()),
            remote_agent_url: "https://researcher.example.com/.well-known/agent-card.json".into(),
            agent_name: Some("ResearchAgent".into()),
            a2a_version: Some("1.0".into()),
            operation: "message/stream".into(),
            task_id: Some("task-a2a-1".into()),
            task_state: A2aTaskState::Working,
            has_signed_card: true,
            artifact_count: 2,
            duration_ms: Some(340),
            payload_bytes: 1024,
            is_error: false,
            timestamp_ms: now,
            preview: Some("Delegating report synthesis".into()),
            raw_blob_hash: None,
        };
        storage
            .save_a2a_event(&mut a2a, Some(r#"{"status":{"state":"working"}}"#))
            .unwrap();
        let loaded_a2a = storage.list_session_a2a_events("sess-v2").unwrap();
        assert_eq!(loaded_a2a.len(), 1);
        assert_eq!(loaded_a2a[0].task_state, A2aTaskState::Working);
        assert!(loaded_a2a[0].has_signed_card);

        let agui = AgUiEvent {
            id: "agui-1".into(),
            session_id: "sess-v2".into(),
            run_id: Some("run-1".into()),
            thread_id: Some("thread-1".into()),
            event_type: "STATE_DELTA".into(),
            is_a2ui: false,
            is_interrupt: false,
            patch_ops_count: 2,
            timestamp_ms: now,
            payload_bytes: 256,
            preview: Some("STATE_DELTA (2 ops)".into()),
            payload_json: Some(serde_json::json!({"type":"STATE_DELTA","delta":[{"op":"replace","path":"/status","value":"working"}]})),
        };
        storage.save_ag_ui_event(&agui).unwrap();
        let loaded_agui = storage.list_session_ag_ui_events("sess-v2").unwrap();
        assert_eq!(loaded_agui.len(), 1);
        assert_eq!(loaded_agui[0].patch_ops_count, 2);
    }
}
