//! Import prospective Codex Desktop side-conversation usage captured by the
//! local stdio bridge. Historical ephemeral conversations are intentionally
//! not estimated because their request-level usage is not persisted by Codex.

use crate::config::get_app_config_dir;
use crate::database::{lock_conn, Database};
use crate::error::AppError;
use crate::proxy::usage::calculator::ModelPricing;
use crate::proxy::usage::parser::TokenUsage;
use crate::services::codex_request_tier::{
    effective_cost_multiplier, fill_missing_tier, normalize_requested_tier,
};
use crate::services::session_usage::{
    cost_columns, load_sync_cursors, metadata_modified_nanos, update_sync_state_on_conn,
    SessionSyncResult, SyncCursors,
};
use crate::services::sql_helpers::INPUT_TOKEN_SEMANTICS_TOTAL;
use crate::services::usage_stats::{
    find_model_pricing, merge_reasoning_into_matching_proxy_log_with_id,
    should_skip_session_insert, DedupKey, SESSION_PROXY_DEDUP_WINDOW_SECONDS,
};
use rusqlite::OptionalExtension;
use rust_decimal::Decimal;
use serde::Deserialize;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const CODEX_SIDEBAR_USAGE_PATH_ENV: &str = "CC_SWITCH_CODEX_SIDEBAR_USAGE_PATH";
pub const CODEX_SIDEBAR_USAGE_FILE: &str = "codex-sidebar-usage.jsonl";
const EVENT_ID_PREFIX: &str = "codex_sidebar:usage-v1:";
const TIMING_EVENT_ID_PREFIX: &str = "codex_sidebar:timing-v1:";

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum SidebarSpoolEvent {
    Usage(SidebarUsageEvent),
    Timing(SidebarTimingEvent),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SidebarUsageEvent {
    schema_version: u32,
    event_id: String,
    thread_id: String,
    turn_id: String,
    model: String,
    completed_at_ms: i64,
    #[serde(default)]
    estimated_latency_ms: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_requested_tier")]
    requested_service_tier: Option<String>,
    #[serde(default, deserialize_with = "deserialize_thread_usage")]
    thread_token_usage: Option<SidebarTokenUsage>,
    usage: SidebarTokenUsage,
}

fn deserialize_thread_usage<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<SidebarTokenUsage>, D::Error> {
    // An unusable checkpoint must not discard the original billable event.
    Ok(serde_json::from_value(serde_json::Value::deserialize(deserializer)?).ok())
}

fn deserialize_requested_tier<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    // A malformed optional field must not discard an otherwise billable event.
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_str()
        .and_then(normalize_requested_tier)
        .map(str::to_owned))
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SidebarTokenUsage {
    input_tokens: u64,
    cached_input_tokens: u64,
    #[serde(default)]
    cache_write_input_tokens: Option<u64>,
    output_tokens: u64,
    reasoning_output_tokens: u64,
    total_tokens: u64,
}

// Fixed order and exact integers, not a hash or an estimated delta. Missing
// fields cannot be substituted with zeros for cross-source identification.
type Counters = [u64; 6];

impl SidebarTokenUsage {
    fn counters(&self) -> Option<Counters> {
        Some([
            self.input_tokens,
            self.cached_input_tokens,
            self.cache_write_input_tokens?,
            self.output_tokens,
            self.reasoning_output_tokens,
            self.total_tokens,
        ])
    }
}

fn rollout_counters(v: &serde_json::Value) -> Option<Counters> {
    Some([
        v.get("input_tokens")?.as_u64()?,
        v.get("cached_input_tokens")?.as_u64()?,
        v.get("cache_write_input_tokens")?.as_u64()?,
        v.get("output_tokens")?.as_u64()?,
        v.get("reasoning_output_tokens")?.as_u64()?,
        v.get("total_tokens")?.as_u64()?,
    ])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct UsageCheckpoint([Counters; 2]);

impl UsageCheckpoint {
    fn new(total: Counters, last: Counters) -> Option<Self> {
        let valid = |[input, read, write, output, reasoning, sum]: Counters| {
            read.checked_add(write).is_some_and(|v| v <= input)
                && reasoning <= output
                && input.checked_add(output) == Some(sum)
        };
        (last[5] > 0 && valid(total) && valid(last) && total.iter().zip(last).all(|(t, l)| *t >= l))
            .then_some(Self([total, last]))
    }

    pub(super) fn from_rollout(
        total: &serde_json::Value,
        last: &serde_json::Value,
    ) -> Option<Self> {
        Self::new(rollout_counters(total)?, rollout_counters(last)?)
    }

    fn key(&self) -> String {
        serde_json::to_string(&self.0).expect("integer arrays serialize")
    }
}

#[derive(Debug)]
pub(super) struct RolloutProof {
    pub(super) thread: String,
    pub(super) turn: String,
    pub(super) response: String,
    pub(super) checkpoint: UsageCheckpoint,
    pub(super) ambiguous: bool,
}

impl RolloutProof {
    pub(super) fn from_record(p: &serde_json::Value, owner: Option<&str>) -> Option<Self> {
        let thread = p.get("thread_id")?.as_str()?;
        if Some(thread) != owner || thread.is_empty() {
            return None;
        }
        Some(Self {
            thread: thread.to_owned(),
            turn: p
                .get("turn_id")?
                .as_str()
                .filter(|s| !s.is_empty())?
                .to_owned(),
            response: p
                .get("response_id")?
                .as_str()
                .filter(|s| !s.trim().is_empty())?
                .to_owned(),
            checkpoint: UsageCheckpoint::from_rollout(
                p.get("thread_token_usage")?,
                p.get("usage")?,
            )?,
            ambiguous: false,
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SidebarTimingEvent {
    schema_version: u32,
    event_id: String,
    target_event_id: String,
    thread_id: String,
    turn_id: String,
    #[allow(dead_code)]
    completed_at_ms: i64,
    duration_ms: u64,
    first_token_ms: Option<u64>,
}

impl SidebarUsageEvent {
    fn id_matches_scope(&self) -> bool {
        self.event_id.starts_with(&format!(
            "{EVENT_ID_PREFIX}{}:{}:",
            self.thread_id, self.turn_id
        ))
    }

    fn scoped_tier(&self) -> Option<&str> {
        self.requested_service_tier
            .as_deref()
            .filter(|_| self.id_matches_scope())
    }

    fn checkpoint(&self) -> Option<UsageCheckpoint> {
        let id = self.event_id.strip_prefix(EVENT_ID_PREFIX)?;
        let (scope, seq) = id.rsplit_once(':')?;
        if scope != format!("{}:{}", self.thread_id, self.turn_id)
            || !seq
                .parse::<u64>()
                .ok()
                .is_some_and(|n| n > 0 && n.to_string() == seq)
        {
            return None;
        }
        UsageCheckpoint::new(
            self.thread_token_usage.as_ref()?.counters()?,
            self.usage.counters()?,
        )
    }

    fn validate(&self) -> Result<(), String> {
        if self.schema_version != 1 {
            return Err(format!("unsupported schemaVersion {}", self.schema_version));
        }
        if !self.event_id.starts_with(EVENT_ID_PREFIX) {
            return Err("invalid eventId namespace".to_string());
        }
        if self.thread_id.trim().is_empty() || self.turn_id.trim().is_empty() {
            return Err("threadId and turnId are required".to_string());
        }
        self.request_latency_ms()?;
        Ok(())
    }

    fn request_latency_ms(&self) -> Result<Option<i64>, String> {
        match self.estimated_latency_ms {
            Some(value) if value == 0 || value > i64::MAX as u64 => {
                Err("estimatedLatencyMs must be positive and not exceed i64::MAX".to_string())
            }
            value => Ok(value.map(|value| value as i64)),
        }
    }

    fn token_usage(&self) -> Result<TokenUsage, String> {
        let input_tokens = to_u32("inputTokens", self.usage.input_tokens)?;
        let output_tokens = to_u32("outputTokens", self.usage.output_tokens)?;
        let reasoning_output_tokens =
            to_u32("reasoningOutputTokens", self.usage.reasoning_output_tokens)?;
        let cache_read_tokens = to_u32("cachedInputTokens", self.usage.cached_input_tokens)?;
        let cache_creation_tokens = to_u32(
            "cacheWriteInputTokens",
            self.usage.cache_write_input_tokens.unwrap_or(0),
        )?;

        Ok(TokenUsage {
            input_tokens,
            output_tokens,
            reasoning_output_tokens,
            cache_read_tokens,
            cache_creation_tokens,
            cache_creation_1h_tokens: 0,
            model: Some(self.model.clone()),
            message_id: None,
        })
    }
}

impl SidebarTimingEvent {
    fn validate(&self) -> Result<(), String> {
        if self.schema_version != 1 {
            return Err(format!("unsupported schemaVersion {}", self.schema_version));
        }
        if !self.event_id.starts_with(TIMING_EVENT_ID_PREFIX) {
            return Err("invalid timing eventId namespace".to_string());
        }
        if !self.target_event_id.starts_with(EVENT_ID_PREFIX) {
            return Err("invalid targetEventId namespace".to_string());
        }
        if self.thread_id.trim().is_empty() || self.turn_id.trim().is_empty() {
            return Err("threadId and turnId are required".to_string());
        }
        let expected_target_prefix =
            format!("{EVENT_ID_PREFIX}{}:{}:", self.thread_id, self.turn_id);
        if !self.target_event_id.starts_with(&expected_target_prefix) {
            return Err("targetEventId does not match threadId/turnId".to_string());
        }
        Ok(())
    }
}

impl SidebarSpoolEvent {
    fn event_id(&self) -> &str {
        match self {
            Self::Usage(event) => &event.event_id,
            Self::Timing(event) => &event.event_id,
        }
    }

    fn validate(&self) -> Result<(), String> {
        match self {
            Self::Usage(event) => event.validate(),
            Self::Timing(event) => event.validate(),
        }
    }
}

fn to_u32(field: &str, value: u64) -> Result<u32, String> {
    u32::try_from(value).map_err(|_| format!("{field} exceeds u32"))
}

pub fn sidebar_usage_path() -> PathBuf {
    std::env::var_os(CODEX_SIDEBAR_USAGE_PATH_ENV)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| get_app_config_dir().join(CODEX_SIDEBAR_USAGE_FILE))
}

pub fn sync_codex_sidebar_usage(db: &Database) -> Result<SessionSyncResult, AppError> {
    sync_codex_sidebar_usage_file(db, &sidebar_usage_path())
}

/// Run after the rollout importer in the same sync worker: only sidebar checks
/// for an existing rollout row, not the other way around.
pub(crate) fn sync_codex_sidebar_usage_with_cursors(
    db: &Database,
    cursors: &SyncCursors,
) -> Result<SessionSyncResult, AppError> {
    sync_sidebar_file_with_cursors(db, &sidebar_usage_path(), cursors)
}

pub(super) fn sync_codex_sidebar_usage_file(
    db: &Database,
    path: &Path,
) -> Result<SessionSyncResult, AppError> {
    if !path.is_file() {
        return Ok(SessionSyncResult::default());
    }
    sync_sidebar_file_with_cursors(db, path, &load_sync_cursors(db)?)
}

fn sync_sidebar_file_with_cursors(
    db: &Database,
    path: &Path,
    cursors: &SyncCursors,
) -> Result<SessionSyncResult, AppError> {
    if !path.is_file() {
        return Ok(SessionSyncResult::default());
    }

    let metadata = fs::metadata(path).map_err(|error| {
        AppError::Config(format!(
            "read Codex sidebar usage metadata failed {}: {error}",
            path.display()
        ))
    })?;
    let modified = metadata_modified_nanos(&metadata);
    let file_len = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
    let path_key = path.to_string_lossy().to_string();
    let cursor = cursors.get(&path_key);
    let last_modified = cursor.map_or(0, |cursor| cursor.last_modified);
    // Sidebar's existing cursor stores a byte offset in last_line_offset.
    let saved_offset = cursor.map_or(0, |cursor| cursor.last_line_offset);

    if modified == last_modified && saved_offset == file_len {
        return Ok(SessionSyncResult {
            files_scanned: 1,
            ..SessionSyncResult::default()
        });
    }

    let start_offset = if saved_offset >= 0 && saved_offset <= file_len {
        saved_offset
    } else {
        0
    };
    let mut file = File::open(path).map_err(|error| {
        AppError::Config(format!(
            "open Codex sidebar usage failed {}: {error}",
            path.display()
        ))
    })?;
    file.seek(SeekFrom::Start(start_offset as u64))
        .map_err(|error| {
            AppError::Config(format!(
                "seek Codex sidebar usage failed {}: {error}",
                path.display()
            ))
        })?;

    let mut reader = BufReader::new(file);
    let mut result = SessionSyncResult {
        files_scanned: 1,
        ..SessionSyncResult::default()
    };
    let mut events = Vec::new();
    let mut processed_offset = start_offset;

    loop {
        let mut bytes = Vec::new();
        let read = reader.read_until(b'\n', &mut bytes).map_err(|error| {
            AppError::Config(format!(
                "read Codex sidebar usage failed {}: {error}",
                path.display()
            ))
        })?;
        if read == 0 {
            break;
        }

        // Leave an in-progress append for the next synchronization pass.
        if !bytes.ends_with(b"\n") {
            break;
        }
        processed_offset = processed_offset.saturating_add(read as i64);
        while matches!(bytes.last(), Some(b'\n' | b'\r')) {
            bytes.pop();
        }
        if bytes.is_empty() {
            continue;
        }

        let event = match serde_json::from_slice::<SidebarSpoolEvent>(&bytes) {
            Ok(event) => event,
            Err(error) => {
                result.skipped = result.skipped.saturating_add(1);
                result.errors.push(format!(
                    "Codex sidebar usage JSON parse failed at byte {}: {error}",
                    processed_offset.saturating_sub(read as i64)
                ));
                continue;
            }
        };

        if let Err(error) = event.validate() {
            result.skipped = result.skipped.saturating_add(1);
            result.errors.push(format!(
                "Codex sidebar usage event {} skipped: {error}",
                event.event_id()
            ));
            continue;
        }

        events.push(event);
    }

    // Match the v3.19.2 session importer: write one spool pass in a transaction
    // and advance its byte cursor in the same commit. A failed commit therefore
    // cannot leave the cursor ahead of the imported rows.
    let conn = lock_conn!(db.conn);
    let tx = conn
        .unchecked_transaction()
        .map_err(|error| AppError::Database(format!("start Codex sidebar batch: {error}")))?;
    let mut pricing = HashMap::new();
    for event in &events {
        match event {
            SidebarSpoolEvent::Usage(event) => {
                match insert_sidebar_usage_on_conn(&tx, event, &mut pricing) {
                    Ok(true) => result.imported = result.imported.saturating_add(1),
                    Ok(false) => result.skipped = result.skipped.saturating_add(1),
                    Err(error) => {
                        result.skipped = result.skipped.saturating_add(1);
                        result
                            .errors
                            .push(format!("Codex sidebar event {}: {error}", event.event_id));
                    }
                }
            }
            SidebarSpoolEvent::Timing(event) => match apply_sidebar_timing_on_conn(&tx, event) {
                Ok(true) => result.imported = result.imported.saturating_add(1),
                Ok(false) => {}
                Err(error) => {
                    result.skipped = result.skipped.saturating_add(1);
                    result
                        .errors
                        .push(format!("Codex sidebar timing {}: {error}", event.event_id));
                }
            },
        }
    }
    update_sync_state_on_conn(&tx, &path_key, modified, processed_offset)?;
    tx.commit()
        .map_err(|error| AppError::Database(format!("commit Codex sidebar batch: {error}")))?;

    if result.imported > 0 {
        log::info!(
            "[CODEX-SIDEBAR-SYNC] imported {}, skipped {}",
            result.imported,
            result.skipped
        );
    }
    Ok(result)
}

fn apply_sidebar_timing_on_conn(
    conn: &rusqlite::Connection,
    event: &SidebarTimingEvent,
) -> Result<bool, AppError> {
    let duration_ms = event.duration_ms.min(i64::MAX as u64) as i64;
    let first_token_ms = event
        .first_token_ms
        .map(|value| value.min(i64::MAX as u64) as i64);
    let stored = conn
        .prepare_cached(
            "INSERT INTO codex_sidebar_event_map (
                event_id, target_request_id, target_data_source, thread_id, turn_id,
                duration_ms, first_token_ms
             ) VALUES (?1, NULL, NULL, ?2, ?3, ?4, ?5)
             ON CONFLICT(event_id) DO UPDATE SET
                thread_id = excluded.thread_id,
                turn_id = excluded.turn_id,
                duration_ms = excluded.duration_ms,
                first_token_ms = excluded.first_token_ms
             WHERE codex_sidebar_event_map.thread_id != excluded.thread_id
                OR codex_sidebar_event_map.turn_id != excluded.turn_id
                OR codex_sidebar_event_map.duration_ms IS NOT excluded.duration_ms
                OR codex_sidebar_event_map.first_token_ms IS NOT excluded.first_token_ms",
        )
        .and_then(|mut statement| {
            statement.execute(rusqlite::params![
                event.target_event_id,
                event.thread_id,
                event.turn_id,
                duration_ms,
                first_token_ms
            ])
        })
        .map_err(|error| {
            AppError::Database(format!("store Codex sidebar timing failed: {error}"))
        })?;
    let applied = apply_stored_sidebar_timing_on_conn(conn, &event.target_event_id)?;
    Ok(stored > 0 || applied)
}

fn record_sidebar_usage_target_on_conn(
    conn: &rusqlite::Connection,
    event: &SidebarUsageEvent,
    target_request_id: &str,
    target_data_source: &str,
) -> Result<(), AppError> {
    conn.prepare_cached(
        "INSERT INTO codex_sidebar_event_map (
            event_id, target_request_id, target_data_source, thread_id, turn_id,
            duration_ms, first_token_ms
         ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL)
         ON CONFLICT(event_id) DO UPDATE SET
            target_request_id = excluded.target_request_id,
            target_data_source = excluded.target_data_source,
            thread_id = excluded.thread_id,
            turn_id = excluded.turn_id",
    )
    .and_then(|mut statement| {
        statement.execute(rusqlite::params![
            event.event_id,
            target_request_id,
            target_data_source,
            event.thread_id,
            event.turn_id
        ])
    })
    .map_err(|error| {
        AppError::Database(format!("store Codex sidebar usage target failed: {error}"))
    })?;
    apply_stored_sidebar_timing_on_conn(conn, &event.event_id)?;
    Ok(())
}

fn apply_stored_sidebar_timing_on_conn(
    conn: &rusqlite::Connection,
    event_id: &str,
) -> Result<bool, AppError> {
    let mapping = conn
        .prepare_cached(
            "SELECT target_request_id, target_data_source, duration_ms, first_token_ms
               FROM codex_sidebar_event_map
              WHERE event_id = ?1",
        )
        .and_then(|mut statement| {
            statement
                .query_row([event_id], |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                    ))
                })
                .optional()
        })
        .map_err(|error| {
            AppError::Database(format!("load Codex sidebar timing target failed: {error}"))
        })?;
    let Some((
        Some(target_request_id),
        Some(target_data_source),
        Some(duration_ms),
        first_token_ms,
    )) = mapping
    else {
        return Ok(false);
    };

    // A proxy row already has request-scoped timing. Do not replace it with
    // turn-scoped sidebar timing.
    if target_data_source == "proxy" {
        return Ok(false);
    }

    let updated = conn
        .prepare_cached(
            "UPDATE proxy_request_logs
                SET first_token_ms = ?3,
                    duration_ms = ?2
              WHERE request_id = ?1
                AND data_source = ?4
                AND data_source IN ('codex_session', 'codex_sidebar')
                AND (data_source = 'codex_sidebar' OR latency_ms = 0)
                AND (
                    first_token_ms IS NOT ?3
                    OR duration_ms IS NOT ?2
                )",
        )
        .and_then(|mut statement| {
            statement.execute(rusqlite::params![
                target_request_id,
                duration_ms,
                first_token_ms,
                target_data_source
            ])
        })
        .map_err(|error| {
            AppError::Database(format!("apply Codex sidebar timing failed: {error}"))
        })?;
    Ok(updated > 0)
}

fn insert_sidebar_usage_on_conn(
    conn: &rusqlite::Connection,
    event: &SidebarUsageEvent,
    pricing_cache: &mut HashMap<String, Option<ModelPricing>>,
) -> Result<bool, AppError> {
    let usage = event
        .token_usage()
        .map_err(|error| AppError::Config(format!("invalid sidebar usage: {error}")))?;
    let latency_ms = event
        .request_latency_ms()
        .map_err(|error| AppError::Config(format!("invalid sidebar usage: {error}")))?;
    if !usage.has_billable_tokens() {
        return Ok(false);
    }

    let created_at = if event.completed_at_ms > 0 {
        event.completed_at_ms / 1000
    } else {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0)
    };
    let model = if event.model.trim().is_empty() {
        "unknown"
    } else {
        event.model.trim()
    };
    if let Some(updated) =
        enrich_recorded_sidebar_usage_on_conn(conn, event, &usage, model, latency_ms)?
    {
        return Ok(updated);
    }
    let dedup_key = DedupKey {
        app_type: "codex",
        data_source: "codex_sidebar",
        model,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        reasoning_output_tokens: usage.reasoning_output_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        cache_creation_tokens: usage.cache_creation_tokens,
        cache_creation_tokens_known: true,
        created_at,
    };

    if let Some(request_id) = merge_reasoning_into_matching_proxy_log_with_id(conn, &dedup_key)? {
        record_sidebar_usage_target_on_conn(conn, event, &request_id, "proxy")?;
        return Ok(false);
    }
    if let Some(request_id) =
        merge_reasoning_into_matching_codex_session(conn, event, &usage, model, created_at)?
    {
        record_sidebar_usage_target_on_conn(conn, event, &request_id, "codex_session")?;
        return Ok(false);
    }
    if should_skip_session_insert(conn, &event.event_id, &dedup_key)? {
        if let Some(data_source) = request_data_source_on_conn(conn, &event.event_id)? {
            record_sidebar_usage_target_on_conn(conn, event, &event.event_id, &data_source)?;
        }
        return Ok(false);
    }

    let pricing = pricing_cache
        .entry(model.to_string())
        .or_insert_with(|| find_model_pricing(conn, model));
    let tier = event.scoped_tier();
    let multiplier = effective_cost_multiplier(Decimal::ONE, tier);
    let [input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost] =
        cost_columns("codex", &usage, pricing.as_ref(), multiplier);

    let inserted = conn
        .prepare_cached(
            "INSERT OR IGNORE INTO proxy_request_logs (
                request_id, provider_id, app_type, model, request_model, pricing_model,
                input_tokens, output_tokens, reasoning_output_tokens,
                cache_read_tokens, cache_creation_tokens, input_token_semantics,
                input_cost_usd, output_cost_usd, cache_read_cost_usd,
                cache_creation_cost_usd, total_cost_usd,
                latency_ms, first_token_ms, status_code, error_message, session_id,
                provider_type, is_streaming, cost_multiplier, created_at, data_source,
                requested_service_tier
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28
             )",
        )
        .and_then(|mut statement| {
            statement.execute(rusqlite::params![
                event.event_id,
                "_codex_sidebar",
                "codex",
                model,
                model,
                model,
                usage.input_tokens,
                usage.output_tokens,
                usage.reasoning_output_tokens,
                usage.cache_read_tokens,
                usage.cache_creation_tokens,
                INPUT_TOKEN_SEMANTICS_TOTAL,
                input_cost,
                output_cost,
                cache_read_cost,
                cache_creation_cost,
                total_cost,
                latency_ms.unwrap_or(0),
                Option::<i64>::None,
                200i64,
                Option::<String>::None,
                event.thread_id,
                Some("codex_sidebar"),
                1i64,
                format!("{multiplier:.1}"),
                created_at,
                "codex_sidebar",
                tier,
            ])
        })
        .map_err(|error| {
            AppError::Database(format!("insert Codex sidebar usage failed: {error}"))
        })?;
    if inserted > 0 {
        record_sidebar_usage_target_on_conn(conn, event, &event.event_id, "codex_sidebar")?;
        if let Some(proof) = event.checkpoint() {
            conn.execute(
                "UPDATE codex_sidebar_event_map SET usage_checkpoint = ?2 WHERE event_id = ?1",
                rusqlite::params![event.event_id, proof.key()],
            )?;
        }
    }
    Ok(inserted > 0)
}

/// Rollout arrived second. Claim only a unique, self-owned sidebar detail
/// with an exact thread checkpoint and last usage. Caller holds the rollout transaction.
pub(super) fn claim_sidebar_request(
    conn: &rusqlite::Connection,
    request_id: &str,
    model: &str,
    proof: &RolloutProof,
    requested_tier: Option<&str>,
) -> Result<bool, AppError> {
    let key = proof.checkpoint.key();
    // The alias outlives detail pruning. A cursor rewind must not rebill a rollup.
    let mapped: Option<String> = conn
        .prepare_cached(
            "SELECT event_id FROM codex_sidebar_event_map
          WHERE rollout_request_id = ?1 AND rollout_response_id = ?2
            AND thread_id = ?3 AND turn_id = ?4 AND usage_checkpoint = ?5
            AND target_request_id = event_id AND target_data_source = 'codex_sidebar'",
        )?
        .query_row(
            rusqlite::params![request_id, proof.response, proof.thread, proof.turn, key],
            |r| r.get(0),
        )
        .optional()?;
    let replay = mapped.is_some();
    if replay && requested_tier.is_none() {
        return Ok(true);
    }
    let event_id = match mapped {
        Some(id) => id,
        None if proof.ambiguous => return Ok(false),
        None => {
            let id: Option<String> = conn
                .prepare_cached(
                    "SELECT event_id FROM codex_sidebar_event_map
                  WHERE thread_id = ?1 AND turn_id = ?2 AND usage_checkpoint = ?3
                    AND target_request_id = event_id AND target_data_source = 'codex_sidebar'
                    AND rollout_request_id IS NULL AND rollout_response_id IS NULL
                    AND (SELECT COUNT(*) FROM codex_sidebar_event_map
                         WHERE thread_id = ?1 AND turn_id = ?2 AND usage_checkpoint = ?3) = 1
                    AND NOT EXISTS (SELECT 1 FROM proxy_request_logs WHERE request_id = ?4)",
                )?
                .query_row(
                    rusqlite::params![proof.thread, proof.turn, key, request_id],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(id) = id else {
                return Ok(false);
            };
            id
        }
    };
    let [input, read, write, output, reasoning, _] = proof.checkpoint.0[1];
    if [input, read, write, output, reasoning]
        .into_iter()
        .any(|n| n > u64::from(u32::MAX))
    {
        return Ok(false);
    }
    let tier_missing: Option<bool> = conn
        .prepare_cached(
            "SELECT requested_service_tier IS NULL FROM proxy_request_logs
          WHERE request_id = ?1 AND session_id = ?2 AND app_type = 'codex'
            AND data_source = 'codex_sidebar' AND status_code = 200
            AND model = ?3 COLLATE NOCASE AND input_token_semantics = ?4
            AND input_tokens = ?5 AND cache_read_tokens = ?6
            AND cache_creation_tokens = ?7 AND output_tokens = ?8 AND reasoning_output_tokens = ?9",
        )?
        .query_row(
            rusqlite::params![
                event_id,
                proof.thread,
                model,
                INPUT_TOKEN_SEMANTICS_TOTAL,
                input as i64,
                read as i64,
                write as i64,
                output as i64,
                reasoning as i64
            ],
            |r| r.get(0),
        )
        .optional()?;
    let Some(tier_missing) = tier_missing else {
        return Ok(replay);
    };
    if !replay && conn.prepare_cached(
        "UPDATE OR IGNORE codex_sidebar_event_map SET rollout_request_id = ?2, rollout_response_id = ?3
          WHERE event_id = ?1 AND rollout_request_id IS NULL AND rollout_response_id IS NULL"
    )?.execute(rusqlite::params![event_id, request_id, proof.response])? != 1 {
        return Ok(false);
    }
    if tier_missing {
        fill_missing_tier(conn, &event_id, requested_tier)?;
    }
    Ok(true)
}

// A repeated event is bound to its original target, even after detail pruning.
// Never run fingerprint matching again for late reasoning or request timing.
fn enrich_recorded_sidebar_usage_on_conn(
    conn: &rusqlite::Connection,
    event: &SidebarUsageEvent,
    usage: &TokenUsage,
    model: &str,
    latency_ms: Option<i64>,
) -> Result<Option<bool>, AppError> {
    let mapping = conn
        .query_row(
            "SELECT target_request_id, target_data_source, thread_id, turn_id, usage_checkpoint
         FROM codex_sidebar_event_map WHERE event_id = ?1",
            [&event.event_id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()?;
    let target = match mapping {
        Some((_, _, thread_id, turn_id, _))
            if thread_id != event.thread_id || turn_id != event.turn_id =>
        {
            return Ok(Some(false));
        }
        Some((Some(request_id), Some(data_source), _, _, checkpoint)) => {
            (request_id, data_source, checkpoint)
        }
        Some((Some(_), None, _, _, _)) => return Ok(Some(false)),
        _ => {
            let Some(data_source) = request_data_source_on_conn(conn, &event.event_id)? else {
                // A timing-only mapping does not mean the first usage was imported.
                return Ok(None);
            };
            if !event.id_matches_scope() {
                // Do not bind a legacy row to a conflicting thread or turn on replay.
                return Ok(Some(false));
            }
            // Preserve identity for legacy detail rows that predate the event map.
            conn.execute(
                "INSERT INTO codex_sidebar_event_map (
                    event_id, target_request_id, target_data_source, thread_id, turn_id
                 ) VALUES (?1, ?1, ?2, ?3, ?4)
                 ON CONFLICT(event_id) DO UPDATE SET
                    target_request_id = excluded.target_request_id,
                    target_data_source = excluded.target_data_source",
                rusqlite::params![event.event_id, data_source, event.thread_id, event.turn_id],
            )?;
            (event.event_id.clone(), data_source, None)
        }
    };
    if let (Some(stored), Some(current)) = (target.2.as_deref(), event.checkpoint()) {
        let key = current.key();
        if stored != key {
            let prior = serde_json::from_str::<[Counters; 2]>(stored).ok();
            let same_billable = prior.is_some_and(|old| {
                old.iter()
                    .zip(current.0)
                    .all(|(a, b)| [0, 1, 2, 3, 5].iter().all(|&i| a[i] == b[i]))
            });
            if !same_billable {
                // A restarted observer can reuse an ordinal for another request.
                // Disqualify unclaimed evidence; never reassign a claimed alias.
                conn.execute(
                    "UPDATE codex_sidebar_event_map SET usage_checkpoint = ''
                    WHERE event_id = ?1 AND rollout_request_id IS NULL AND usage_checkpoint != ''",
                    [&event.event_id],
                )?;
                return Ok(Some(false));
            }
            if prior.is_some_and(|old| old.iter().zip(current.0).all(|(a, b)| b[4] >= a[4])) {
                conn.execute(
                    "UPDATE codex_sidebar_event_map SET usage_checkpoint = ?2
                    WHERE event_id = ?1 AND rollout_request_id IS NULL",
                    rusqlite::params![event.event_id, key],
                )?;
            }
        }
    }
    let mut updated = conn.execute(
        "UPDATE proxy_request_logs SET reasoning_output_tokens = ?2
         WHERE request_id = ?1 AND app_type = 'codex'
           AND COALESCE(data_source, 'proxy') = ?3
           AND LOWER(model) = LOWER(?4)
           AND input_tokens = ?5 AND output_tokens = ?6
           AND cache_read_tokens = ?7 AND cache_creation_tokens = ?8
           AND reasoning_output_tokens < ?2",
        rusqlite::params![
            target.0,
            usage.reasoning_output_tokens,
            target.1,
            model,
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_creation_tokens
        ],
    )?;
    if let Some(latency_ms) = latency_ms.filter(|_| target.1 == "codex_sidebar") {
        updated += conn.execute(
            "UPDATE proxy_request_logs SET latency_ms = ?2
             WHERE request_id = ?1 AND app_type = 'codex' AND data_source = 'codex_sidebar'
               AND LOWER(model) = LOWER(?3)
               AND input_tokens = ?4 AND output_tokens = ?5
               AND cache_read_tokens = ?6 AND cache_creation_tokens = ?7
               AND latency_ms != ?2",
            rusqlite::params![
                target.0,
                latency_ms,
                model,
                usage.input_tokens,
                usage.output_tokens,
                usage.cache_read_tokens,
                usage.cache_creation_tokens
            ],
        )?;
    }
    // Fingerprint matches also create event-map entries. Even on replay they
    // identify the dedup target, not the request whose price may be changed.
    let tier_filled = if let Some(tier) = event.scoped_tier().filter(|_| target.0 == event.event_id)
    {
        let same_row: bool = conn
            .prepare_cached(
                "SELECT EXISTS(
                    SELECT 1 FROM proxy_request_logs
                     WHERE request_id = ?1 AND app_type = 'codex'
                       AND COALESCE(data_source, 'proxy') = ?2
                       AND (session_id IS NULL OR session_id = ?3)
                       AND LOWER(model) = LOWER(?4)
                       AND input_tokens = ?5 AND output_tokens = ?6
                       AND cache_read_tokens = ?7 AND cache_creation_tokens = ?8
                       AND requested_service_tier IS NULL
                )",
            )?
            .query_row(
                rusqlite::params![
                    event.event_id,
                    target.1,
                    event.thread_id,
                    model,
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.cache_read_tokens,
                    usage.cache_creation_tokens
                ],
                |row| row.get(0),
            )?;
        same_row && fill_missing_tier(conn, &event.event_id, Some(tier))?
    } else {
        false
    };
    if updated > 0 {
        crate::usage_events::notify_log_recorded();
    }
    Ok(Some(updated > 0 || tier_filled))
}

fn request_data_source_on_conn(
    conn: &rusqlite::Connection,
    request_id: &str,
) -> Result<Option<String>, AppError> {
    conn.prepare_cached(
        "SELECT COALESCE(data_source, 'proxy')
           FROM proxy_request_logs
          WHERE request_id = ?1",
    )
    .and_then(|mut statement| {
        statement
            .query_row([request_id], |row| row.get(0))
            .optional()
    })
    .map_err(|error| {
        AppError::Database(format!(
            "load Codex sidebar request data source failed: {error}"
        ))
    })
}

/// Prefer the rollout-derived row when a nominally ephemeral thread is also
/// persisted by Codex. The thread id plus the exact token fingerprint prevents
/// an unrelated request in the same time window from suppressing the sidebar
/// event. A missing reasoning count on the older row is completed in place.
fn merge_reasoning_into_matching_codex_session(
    conn: &rusqlite::Connection,
    event: &SidebarUsageEvent,
    usage: &TokenUsage,
    model: &str,
    created_at: i64,
) -> Result<Option<String>, AppError> {
    let matching = conn
        .prepare_cached(
            "SELECT request_id, reasoning_output_tokens
               FROM proxy_request_logs
              WHERE app_type = 'codex'
                AND data_source = 'codex_session'
                AND session_id = ?1
                AND input_tokens = ?3
                AND output_tokens = ?4
                AND (reasoning_output_tokens = ?5 OR reasoning_output_tokens = 0 OR ?5 = 0)
                AND cache_read_tokens = ?6
                AND (cache_creation_tokens = ?7
                     OR (cache_creation_tokens = 0 AND input_token_semantics = 0))
                AND created_at BETWEEN ?8 - ?9 AND ?8 + ?9
                AND (
                    LOWER(model) = LOWER(?2)
                    OR LOWER(model) = 'unknown'
                    OR LOWER(?2) = 'unknown'
                )
              ORDER BY ABS(created_at - ?8), created_at
              LIMIT 1",
        )
        .and_then(|mut statement| {
            statement
                .query_row(
                    rusqlite::params![
                        event.thread_id,
                        model,
                        usage.input_tokens as i64,
                        usage.output_tokens as i64,
                        usage.reasoning_output_tokens as i64,
                        usage.cache_read_tokens as i64,
                        usage.cache_creation_tokens as i64,
                        created_at,
                        SESSION_PROXY_DEDUP_WINDOW_SECONDS,
                    ],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?.max(0) as u32,
                        ))
                    },
                )
                .optional()
        })
        .map_err(|error| {
            AppError::Database(format!(
                "query matching Codex session for sidebar usage failed: {error}"
            ))
        })?;

    let Some((request_id, existing_reasoning)) = matching else {
        return Ok(None);
    };
    if usage.reasoning_output_tokens > existing_reasoning {
        let updated = conn
            .execute(
                "UPDATE proxy_request_logs
                SET reasoning_output_tokens = ?2
              WHERE request_id = ?1 AND reasoning_output_tokens < ?2",
                rusqlite::params![request_id, usage.reasoning_output_tokens as i64],
            )
            .map_err(|error| {
                AppError::Database(format!(
                    "complete matching Codex session reasoning tokens failed: {error}"
                ))
            })?;
        if updated > 0 {
            crate::usage_events::notify_log_recorded();
        }
    }
    Ok(Some(request_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::session_usage::get_sync_state;
    use std::io::Write;
    use tempfile::tempdir;

    fn event(event_id: &str, input: u64, output: u64, reasoning: u64) -> serde_json::Value {
        serde_json::json!({
            "schemaVersion": 1,
            "eventId": event_id,
            "threadId": "thread-side",
            "turnId": "turn-side",
            "model": "gpt-5.6-sol",
            "completedAtMs": 1_800_000_000_000i64,
            "usage": {
                "inputTokens": input,
                "cachedInputTokens": 100,
                "cacheWriteInputTokens": 5,
                "outputTokens": output,
                "reasoningOutputTokens": reasoning,
                "totalTokens": input + output
            }
        })
    }

    fn timing_event(
        target_event_id: &str,
        duration_ms: u64,
        first_token_ms: u64,
    ) -> serde_json::Value {
        serde_json::json!({
            "schemaVersion": 1,
            "eventId": "codex_sidebar:timing-v1:thread-side:turn-side",
            "targetEventId": target_event_id,
            "threadId": "thread-side",
            "turnId": "turn-side",
            "completedAtMs": 1_800_000_010_000i64,
            "durationMs": duration_ms,
            "firstTokenMs": first_token_ms
        })
    }

    fn append_value(path: &Path, value: &serde_json::Value) {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(file, "{value}").unwrap();
    }

    fn with_estimate(mut value: serde_json::Value, latency_ms: u64) -> serde_json::Value {
        value["estimatedLatencyMs"] = serde_json::json!(latency_ms);
        value
    }

    fn billing_snapshot(
        conn: &rusqlite::Connection,
    ) -> Result<Vec<(String, [i64; 5], [String; 5])>, AppError> {
        Ok(conn
            .prepare(
                "SELECT request_id, input_tokens, output_tokens, cache_read_tokens,
                        cache_creation_tokens, input_token_semantics, input_cost_usd,
                        output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd,
                        total_cost_usd FROM proxy_request_logs ORDER BY request_id",
            )?
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    [
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ],
                    [
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                        row.get(10)?,
                    ],
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?)
    }

    fn tier_and_cost(
        conn: &rusqlite::Connection,
        id: &str,
    ) -> Result<(Option<String>, Decimal, Decimal), AppError> {
        let (tier, multiplier, total): (Option<String>, String, String) = conn.query_row(
            "SELECT requested_service_tier, cost_multiplier, total_cost_usd
             FROM proxy_request_logs WHERE request_id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        Ok((tier, multiplier.parse().unwrap(), total.parse().unwrap()))
    }

    fn seed_request(conn: &rusqlite::Connection, id: &str, source: &str) -> Result<(), AppError> {
        conn.execute(
            "INSERT INTO proxy_request_logs (
                request_id, provider_id, app_type, model, input_tokens, output_tokens,
                reasoning_output_tokens, cache_read_tokens, cache_creation_tokens,
                input_token_semantics, latency_ms, status_code, session_id, created_at,
                data_source, input_cost_usd, total_cost_usd, cost_multiplier
             ) VALUES (?1, 'fixture', 'codex', 'gpt-5.6-sol', 1000, 80, 40, 100, 5,
                ?3, 0, 200, 'thread-side', 1800000000, ?2, '0.1', '0.125', '1.25')",
            rusqlite::params![id, source, INPUT_TOKEN_SEMANTICS_TOTAL],
        )?;
        Ok(())
    }

    #[test]
    fn only_the_requested_tier_prices_each_sidebar_request() -> Result<(), AppError> {
        use serde_json::{json, Value};

        let db = Database::memory()?;
        let conn = lock_conn!(db.conn);
        let mut pricing = HashMap::from([(
            "gpt-5.6-sol".into(),
            Some(ModelPricing::from_strings("2", "10", "1", "4").unwrap()),
        )]);
        let fields = [
            (None, None),
            (Some(Value::Null), None),
            (Some(json!("future-tier")), None),
            (Some(json!({"serviceTier": "fast"})), None),
            (Some(json!(2)), None),
            (Some(json!("priority")), Some("fast")),
            (Some(json!("fast")), Some("fast")),
            (Some(json!("standard")), Some("default")),
            (Some(json!("default")), Some("default")),
            (Some(json!("auto")), Some("auto")),
        ];
        let count = fields.len();
        for (i, (raw, expected)) in fields.into_iter().enumerate() {
            let id = format!("{EVENT_ID_PREFIX}thread-side:turn-side:{}", i + 1);
            let mut value = event(&id, 1000, 80, 40);
            value["serviceTier"] = json!("priority");
            value["service_tier"] = json!("fast");
            value["requested_service_tier"] = json!("fast");
            if let Some(raw) = raw {
                value["requestedServiceTier"] = raw;
            }
            let SidebarSpoolEvent::Usage(e) = serde_json::from_value(value).unwrap() else {
                panic!("expected a usage event");
            };
            assert!(insert_sidebar_usage_on_conn(&conn, &e, &mut pricing)?);
            assert!(!insert_sidebar_usage_on_conn(&conn, &e, &mut pricing)?);
            let multiplier = Decimal::from(if expected == Some("fast") { 2 } else { 1 });
            assert_eq!(
                tier_and_cost(&conn, &id)?,
                (
                    expected.map(str::to_owned),
                    multiplier,
                    Decimal::new(271, 5) * multiplier
                )
            );
        }
        let rows = billing_snapshot(&conn)?;
        assert_eq!(rows.len(), count);
        for (_, tokens, amounts) in rows {
            assert_eq!(tokens, [1000, 80, 100, 5, INPUT_TOKEN_SEMANTICS_TOTAL]);
            assert_eq!(
                amounts[..4]
                    .iter()
                    .map(|v| v.parse::<Decimal>().unwrap())
                    .collect::<Vec<_>>(),
                [
                    Decimal::new(179, 5),
                    Decimal::new(8, 4),
                    Decimal::new(1, 4),
                    Decimal::new(2, 5)
                ]
            );
        }
        Ok(())
    }

    #[test]
    fn stable_request_id_fills_a_missing_tier_once_at_the_original_price() -> Result<(), AppError> {
        let id = "codex_sidebar:usage-v1:thread-side:turn-side:1";
        for source in ["codex_sidebar", "codex_session", "proxy"] {
            let db = Database::memory()?;
            let conn = lock_conn!(db.conn);
            seed_request(&conn, id, source)?;
            let mut e: SidebarUsageEvent = serde_json::from_value(event(id, 1000, 80, 40)).unwrap();
            let mut pricing = HashMap::new();
            e.requested_service_tier = Some("fast".into());
            e.thread_id = "other-thread".into();
            assert!(!insert_sidebar_usage_on_conn(&conn, &e, &mut pricing)?);
            e.thread_id = "thread-side".into();
            e.requested_service_tier = None;
            assert!(!insert_sidebar_usage_on_conn(&conn, &e, &mut pricing)?);
            let before = tier_and_cost(&conn, id)?;
            assert_eq!(before, (None, Decimal::new(125, 2), Decimal::new(125, 3)));

            e.requested_service_tier = Some("fast".into());
            e.usage.cached_input_tokens += 1;
            assert!(!insert_sidebar_usage_on_conn(&conn, &e, &mut pricing)?);
            e.usage.cached_input_tokens -= 1;
            e.turn_id = "another-turn".into();
            assert!(!insert_sidebar_usage_on_conn(&conn, &e, &mut pricing)?);
            e.turn_id = "turn-side".into();
            assert_eq!(tier_and_cost(&conn, id)?, before);

            assert!(insert_sidebar_usage_on_conn(&conn, &e, &mut pricing)?);
            for tier in [Some("fast"), None, Some("default")] {
                e.requested_service_tier = tier.map(str::to_owned);
                assert!(!insert_sidebar_usage_on_conn(&conn, &e, &mut pricing)?);
            }
            assert_eq!(
                tier_and_cost(&conn, id)?,
                (
                    Some("fast".into()),
                    Decimal::new(25, 1),
                    Decimal::new(25, 2)
                )
            );
            let rows = billing_snapshot(&conn)?;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].2[0], "0.1");
        }
        Ok(())
    }

    #[test]
    fn unpriced_fast_request_keeps_its_multiplier_for_backfill() -> Result<(), AppError> {
        let db = Database::memory()?;
        let conn = lock_conn!(db.conn);
        let model = "sidebar-tier-test-model";
        let id = "codex_sidebar:usage-v1:thread-side:turn-side:1";
        let mut value = event(id, 1000, 80, 40);
        value["model"] = serde_json::json!(model);
        value["requestedServiceTier"] = serde_json::json!("fast");
        let e: SidebarUsageEvent = serde_json::from_value(value).unwrap();
        let mut pricing = HashMap::from([(model.to_owned(), None)]);
        assert!(insert_sidebar_usage_on_conn(&conn, &e, &mut pricing)?);
        let multiplier = Decimal::from(2);
        assert_eq!(
            tier_and_cost(&conn, id)?,
            (Some("fast".into()), multiplier, Decimal::ZERO)
        );
        conn.execute(
            "INSERT INTO model_pricing (model_id, display_name, input_cost_per_million,
                output_cost_per_million, cache_read_cost_per_million, cache_creation_cost_per_million)
             VALUES (?1, ?1, '2', '10', '1', '4')",
            [model],
        )?;
        for changed in [1, 0] {
            assert_eq!(
                Database::backfill_missing_usage_costs_on_conn(&conn, Some(model))?,
                changed
            );
            assert!(!insert_sidebar_usage_on_conn(&conn, &e, &mut pricing)?);
            assert_eq!(
                tier_and_cost(&conn, id)?,
                (Some("fast".into()), multiplier, Decimal::new(542, 5))
            );
        }
        Ok(())
    }

    #[test]
    fn fingerprint_overlap_does_not_authorize_repricing_on_replay() -> Result<(), AppError> {
        for source in ["proxy", "codex_session"] {
            let db = Database::memory()?;
            let dir = tempdir().unwrap();
            let path = dir.path().join("sidebar.jsonl");
            let cursors = load_sync_cursors(&db)?;
            // As in a sync pass, the surviving row exists after the cursor snapshot.
            let original_rows = {
                let conn = lock_conn!(db.conn);
                seed_request(&conn, "survivor", source)?;
                if source == "codex_session" {
                    // v4.0.43 permits proxy request-model aliases for rollout, not sidebar.
                    seed_request(&conn, "alias-only-proxy", "proxy")?;
                    conn.execute(
                        "UPDATE proxy_request_logs SET request_model = model, model = 'upstream'
                         WHERE request_id = 'alias-only-proxy'",
                        [],
                    )?;
                }
                billing_snapshot(&conn)?
            };
            let first = "codex_sidebar:usage-v1:thread-side:turn-side:1";
            let second = "codex_sidebar:usage-v1:thread-side:turn-side:2";
            let fast = |id: &str| {
                let mut value = event(id, 1000, 80, 40);
                value["requestedServiceTier"] = serde_json::json!("priority");
                value
            };
            append_value(&path, &fast(first));
            append_value(&path, &event(second, 1000, 80, 40));
            let initial = sync_sidebar_file_with_cursors(&db, &path, &cursors)?;
            assert!(initial.errors.is_empty(), "{:?}", initial.errors);
            assert_eq!((initial.imported, initial.skipped), (0, 2));
            let original_price = (None, Decimal::new(125, 2), Decimal::new(125, 3));
            assert_eq!(
                tier_and_cost(&*lock_conn!(db.conn), "survivor")?,
                original_price
            );

            // Both a replay of Fast and new evidence for a previously unlabelled
            // sample hit the persisted map; neither is an independent ID match.
            append_value(&path, &fast(first));
            append_value(&path, &fast(second));
            let replay = sync_sidebar_file_with_cursors(&db, &path, &load_sync_cursors(&db)?)?;
            assert!(replay.errors.is_empty(), "{:?}", replay.errors);
            assert_eq!((replay.imported, replay.skipped), (0, 2));

            let conn = lock_conn!(db.conn);
            let mapped: i64 = conn.query_row(
                "SELECT COUNT(*) FROM codex_sidebar_event_map WHERE target_request_id = 'survivor'
                   AND target_data_source = ?1 AND event_id IN (?2, ?3)",
                rusqlite::params![source, first, second],
                |r| r.get(0),
            )?;
            assert_eq!(mapped, 2);
            assert_eq!(billing_snapshot(&conn)?, original_rows);
            assert_eq!(tier_and_cost(&conn, "survivor")?, original_price);
        }
        Ok(())
    }

    #[test]
    fn request_estimate_is_optional_and_requires_a_positive_i64() {
        let value = event(
            "codex_sidebar:usage-v1:thread-side:turn-side:1",
            1000,
            80,
            40,
        );
        let missing: SidebarUsageEvent = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(missing.request_latency_ms().unwrap(), None);
        assert!(missing.validate().is_ok());

        let mut null = value.clone();
        null["estimatedLatencyMs"] = serde_json::Value::Null;
        let null: SidebarUsageEvent = serde_json::from_value(null).unwrap();
        assert_eq!(null.request_latency_ms().unwrap(), None);

        for estimate in [1, 1250, i64::MAX as u64] {
            let parsed: SidebarUsageEvent =
                serde_json::from_value(with_estimate(value.clone(), estimate)).unwrap();
            assert!(parsed.validate().is_ok());
            assert_eq!(parsed.request_latency_ms().unwrap(), Some(estimate as i64));
        }
        for estimate in [0, i64::MAX as u64 + 1, u64::MAX] {
            let parsed: SidebarUsageEvent =
                serde_json::from_value(with_estimate(value.clone(), estimate)).unwrap();
            assert!(parsed.validate().is_err());
            assert!(parsed.request_latency_ms().is_err());
        }
        for invalid in [
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("1250"),
        ] {
            let mut invalid_event = value.clone();
            invalid_event["estimatedLatencyMs"] = invalid;
            assert!(serde_json::from_value::<SidebarSpoolEvent>(invalid_event).is_err());
        }
    }

    #[test]
    fn request_estimates_preserve_billing_and_do_not_come_from_turn_timing() -> Result<(), AppError>
    {
        let event_id = "codex_sidebar:usage-v1:thread-side:turn-side:1";
        let mut baseline = None;
        for timing_first in [false, true] {
            for estimate in [None, Some(1), Some(1250), Some(i64::MAX as u64)] {
                let db = Database::memory()?;
                let conn = lock_conn!(db.conn);
                let mut value = event(event_id, 1000, 80, 40);
                if let Some(estimate) = estimate {
                    value = with_estimate(value, estimate);
                }
                let usage_event: SidebarUsageEvent = serde_json::from_value(value).unwrap();
                let timing: SidebarTimingEvent =
                    serde_json::from_value(timing_event(event_id, 4200, 700)).unwrap();
                let mut pricing = HashMap::from([(
                    "gpt-5.6-sol".to_string(),
                    Some(ModelPricing::from_strings("2", "10", "1", "4").unwrap()),
                )]);
                if timing_first {
                    assert!(apply_sidebar_timing_on_conn(&conn, &timing)?);
                }
                assert!(insert_sidebar_usage_on_conn(
                    &conn,
                    &usage_event,
                    &mut pricing
                )?);
                if !timing_first {
                    assert!(apply_sidebar_timing_on_conn(&conn, &timing)?);
                }
                assert!(!apply_sidebar_timing_on_conn(&conn, &timing)?);
                assert!(!insert_sidebar_usage_on_conn(
                    &conn,
                    &usage_event,
                    &mut pricing
                )?);
                let row: (i64, Option<i64>, Option<i64>, i64) = conn.query_row(
                    "SELECT latency_ms, first_token_ms, duration_ms, reasoning_output_tokens
                     FROM proxy_request_logs WHERE request_id = ?1",
                    [event_id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )?;
                assert_eq!(
                    row,
                    (estimate.unwrap_or(0) as i64, Some(700), Some(4200), 40)
                );
                let snapshot = billing_snapshot(&conn)?;
                assert_eq!(snapshot.len(), 1);
                assert_eq!(
                    snapshot[0].1,
                    [1000, 80, 100, 5, INPUT_TOKEN_SEMANTICS_TOTAL]
                );
                assert_ne!(snapshot[0].2[4], "0");
                assert_eq!(&snapshot, baseline.get_or_insert_with(|| snapshot.clone()));
            }
        }
        Ok(())
    }

    #[test]
    fn late_same_event_estimate_enriches_once_without_replaying_history() -> Result<(), AppError> {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sidebar.jsonl");
        let event_id = "codex_sidebar:usage-v1:thread-side:turn-side:1";
        let db = Database::memory()?;
        append_value(&path, &event(event_id, 1000, 80, 10));
        assert_eq!(sync_codex_sidebar_usage_file(&db, &path)?.imported, 1);
        append_value(&path, &timing_event(event_id, 4200, 700));
        assert_eq!(sync_codex_sidebar_usage_file(&db, &path)?.imported, 1);
        let before = billing_snapshot(&*lock_conn!(db.conn))?;
        let mut offset = get_sync_state(&db, &path.to_string_lossy())?.1;
        for (estimate, reasoning, imported) in [
            (Some(1250), 10, 1),
            (Some(1250), 10, 0),
            (None, 40, 1),
            (None, 10, 0),
        ] {
            let mut value = event(event_id, 1000, 80, reasoning);
            if let Some(estimate) = estimate {
                value = with_estimate(value, estimate);
            }
            append_value(&path, &value);
            let result = sync_codex_sidebar_usage_file(&db, &path)?;
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert_eq!(result.imported, imported);
            let next_offset = get_sync_state(&db, &path.to_string_lossy())?.1;
            assert!(next_offset > offset);
            assert_eq!(next_offset, fs::metadata(&path).unwrap().len() as i64);
            offset = next_offset;
            let conn = lock_conn!(db.conn);
            assert_eq!(billing_snapshot(&conn)?, before);
            let timing: (i64, i64, i64) = conn.query_row(
                "SELECT latency_ms, first_token_ms, duration_ms FROM proxy_request_logs
                 WHERE request_id = ?1",
                [event_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            assert_eq!(timing, (1250, 700, 4200));
        }
        assert_eq!(sync_codex_sidebar_usage_file(&db, &path)?.imported, 0);
        let conn = lock_conn!(db.conn);
        let reasoning: i64 = conn.query_row(
            "SELECT reasoning_output_tokens FROM proxy_request_logs WHERE request_id = ?1",
            [event_id],
            |row| row.get(0),
        )?;
        assert_eq!(reasoning, 40);
        Ok(())
    }

    #[test]
    fn repeated_event_enriches_only_its_original_mapped_target() -> Result<(), AppError> {
        for (data_source, original_latency) in [
            ("codex_sidebar", 0),
            ("proxy", 1250),
            ("proxy", 0),
            ("codex_session", 1250),
            ("codex_session", 0),
        ] {
            let db = Database::memory()?;
            let conn = lock_conn!(db.conn);
            let event_id = "codex_sidebar:usage-v1:thread-side:turn-side:1";
            let is_sidebar = data_source == "codex_sidebar";
            let target = if is_sidebar {
                event_id
            } else {
                "original-target"
            };
            if !is_sidebar {
                conn.execute(
                    "INSERT INTO proxy_request_logs (
                        request_id, provider_id, app_type, model, input_tokens, output_tokens,
                        cache_read_tokens, cache_creation_tokens, latency_ms, first_token_ms,
                        duration_ms, status_code, created_at, data_source, total_cost_usd,
                        session_id, input_token_semantics
                     ) VALUES (?1, 'provider', 'codex', 'gpt-5.6-sol',
                        1000, 80, 100, 5, ?2, 300, 1250, 200, 1800000000, ?3, '0.125',
                        'thread-side', ?4)",
                    rusqlite::params![
                        target,
                        original_latency,
                        data_source,
                        INPUT_TOKEN_SEMANTICS_TOTAL
                    ],
                )?;
            }
            let mut usage_event: SidebarUsageEvent =
                serde_json::from_value(event(event_id, 1000, 80, 10)).unwrap();
            let mut pricing = HashMap::new();
            assert_eq!(
                insert_sidebar_usage_on_conn(&conn, &usage_event, &mut pricing)?,
                is_sidebar
            );
            if is_sidebar {
                conn.execute(
                    "DELETE FROM codex_sidebar_event_map WHERE event_id = ?1",
                    [event_id],
                )?;
            }
            conn.execute_batch(
                "INSERT INTO proxy_request_logs (
                    request_id, provider_id, app_type, model, input_tokens, output_tokens,
                    cache_read_tokens, cache_creation_tokens, latency_ms, status_code,
                    created_at, data_source, total_cost_usd
                 ) VALUES ('other-proxy', 'provider', 'codex', 'gpt-5.6-sol',
                    1000, 80, 100, 5, 1250, 200, 1800000000, 'proxy', '0.25');",
            )?;
            let before = billing_snapshot(&conn)?;
            for (reasoning, estimate, changed) in [
                (10, Some(800), is_sidebar),
                (30, Some(1500), true),
                (30, Some(1500), false),
                (5, None, false),
                (5, Some(1800), is_sidebar),
            ] {
                usage_event.usage.reasoning_output_tokens = reasoning;
                usage_event.estimated_latency_ms = estimate;
                assert_eq!(
                    insert_sidebar_usage_on_conn(&conn, &usage_event, &mut pricing)?,
                    changed
                );
                assert_eq!(billing_snapshot(&conn)?, before);
            }
            usage_event.usage.reasoning_output_tokens = 60;
            usage_event.estimated_latency_ms = Some(2000);
            usage_event.usage.input_tokens += 1;
            assert!(!insert_sidebar_usage_on_conn(
                &conn,
                &usage_event,
                &mut pricing
            )?);
            usage_event.usage.input_tokens -= 1;
            usage_event.model = "other-model".into();
            assert!(!insert_sidebar_usage_on_conn(
                &conn,
                &usage_event,
                &mut pricing
            )?);
            usage_event.model = "gpt-5.6-sol".into();
            usage_event.thread_id = "other-thread".into();
            assert!(!insert_sidebar_usage_on_conn(
                &conn,
                &usage_event,
                &mut pricing
            )?);
            usage_event.thread_id = "thread-side".into();
            usage_event.turn_id = "other-turn".into();
            assert!(!insert_sidebar_usage_on_conn(
                &conn,
                &usage_event,
                &mut pricing
            )?);
            usage_event.turn_id = "turn-side".into();
            let rows: (i64, i64, i64) = conn.query_row(
                "SELECT COUNT(*), MAX(CASE WHEN request_id = ?1 THEN reasoning_output_tokens END),
                        MAX(CASE WHEN request_id = 'other-proxy' THEN reasoning_output_tokens END)
                 FROM proxy_request_logs",
                [target],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            assert_eq!(rows, (2, 30, 0));
            assert_eq!(billing_snapshot(&conn)?, before);
            let timing: (i64, Option<i64>, Option<i64>) = conn.query_row(
                "SELECT latency_ms, first_token_ms, duration_ms FROM proxy_request_logs
                 WHERE request_id = ?1",
                [target],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            assert_eq!(
                timing,
                if is_sidebar {
                    (1800, None, None)
                } else {
                    (original_latency, Some(300), Some(1250))
                }
            );
            let mapping: (String, String) = conn.query_row(
                "SELECT target_request_id, target_data_source FROM codex_sidebar_event_map
                 WHERE event_id = ?1",
                [event_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(mapping, (target.to_string(), data_source.to_string()));
            conn.execute(
                "DELETE FROM proxy_request_logs WHERE request_id = ?1",
                [target],
            )?;
            assert!(!insert_sidebar_usage_on_conn(
                &conn,
                &usage_event,
                &mut pricing
            )?);
            let remaining: (i64, i64, i64) = conn.query_row(
                "SELECT COUNT(*), MAX(reasoning_output_tokens), MAX(latency_ms)
                 FROM proxy_request_logs",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            assert_eq!(remaining, (1, 0, 1250));
        }
        Ok(())
    }

    #[test]
    fn imports_each_sampling_event_once() -> Result<(), AppError> {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sidebar.jsonl");
        append_value(
            &path,
            &event(
                "codex_sidebar:usage-v1:thread-side:turn-side:1",
                1000,
                80,
                40,
            ),
        );
        append_value(
            &path,
            &event(
                "codex_sidebar:usage-v1:thread-side:turn-side:2",
                1200,
                90,
                50,
            ),
        );
        let db = Database::memory()?;

        let first = sync_codex_sidebar_usage_file(&db, &path)?;
        assert_eq!(first.imported, 2);
        assert_eq!(
            get_sync_state(&db, &path.to_string_lossy())?.1,
            fs::metadata(&path).unwrap().len() as i64
        );
        let second = sync_codex_sidebar_usage_file(&db, &path)?;
        assert_eq!(second.imported, 0);

        append_value(
            &path,
            &event(
                "codex_sidebar:usage-v1:thread-side:turn-side:2",
                1200,
                90,
                50,
            ),
        );
        let replay = sync_codex_sidebar_usage_file(&db, &path)?;
        assert_eq!(replay.imported, 0);

        let conn = lock_conn!(db.conn);
        let row: (i64, i64, i64, i64) = conn.query_row(
            "SELECT COUNT(*), SUM(output_tokens), SUM(reasoning_output_tokens),
                    MIN(input_token_semantics)
               FROM proxy_request_logs
              WHERE data_source = 'codex_sidebar'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        assert_eq!(row, (2, 170, 90, INPUT_TOKEN_SEMANTICS_TOTAL));
        Ok(())
    }

    #[test]
    fn late_turn_timing_preserves_each_sidebar_request_estimate() -> Result<(), AppError> {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sidebar.jsonl");
        let first_id = "codex_sidebar:usage-v1:thread-side:turn-side:1";
        let final_id = "codex_sidebar:usage-v1:thread-side:turn-side:2";
        append_value(&path, &with_estimate(event(first_id, 1000, 80, 40), 1250));
        append_value(&path, &with_estimate(event(final_id, 1200, 90, 50), 1700));
        let db = Database::memory()?;
        assert_eq!(sync_codex_sidebar_usage_file(&db, &path)?.imported, 2);
        let before = billing_snapshot(&*lock_conn!(db.conn))?;

        append_value(&path, &timing_event(final_id, 4_200, 700));
        assert_eq!(sync_codex_sidebar_usage_file(&db, &path)?.imported, 1);
        append_value(&path, &timing_event(final_id, 4_200, 700));
        assert_eq!(sync_codex_sidebar_usage_file(&db, &path)?.imported, 0);

        let conn = lock_conn!(db.conn);
        assert_eq!(billing_snapshot(&conn)?, before);
        let rows = conn
            .prepare(
                "SELECT request_id, latency_ms, first_token_ms, duration_ms
                   FROM proxy_request_logs
                  WHERE data_source = 'codex_sidebar'
                  ORDER BY request_id",
            )?
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(
            rows,
            vec![
                (first_id.to_string(), 1250, None, None),
                (final_id.to_string(), 1700, Some(700), Some(4_200)),
            ]
        );
        Ok(())
    }

    #[test]
    fn timing_follows_usage_merged_into_codex_session_row() -> Result<(), AppError> {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sidebar.jsonl");
        let event_id = "codex_sidebar:usage-v1:thread-side:turn-side:1";
        let session_request_id = "codex_session:thread-v1:thread-side:1";
        let db = Database::memory()?;
        {
            let conn = lock_conn!(db.conn);
            conn.execute(
                "INSERT INTO proxy_request_logs (
                    request_id, provider_id, app_type, model,
                    input_tokens, output_tokens, reasoning_output_tokens,
                    cache_read_tokens, cache_creation_tokens,
                    latency_ms, status_code, session_id, created_at, data_source
                 ) VALUES (?1, '_codex_session', 'codex', 'gpt-5.6-sol',
                    1200, 90, 0, 100, 0, 0, 200, 'thread-side', 1800000000,
                    'codex_session')",
                [session_request_id],
            )?;
        }

        append_value(&path, &with_estimate(event(event_id, 1200, 90, 50), 1700));
        assert_eq!(sync_codex_sidebar_usage_file(&db, &path)?.imported, 0);
        append_value(&path, &timing_event(event_id, 4_200, 700));
        assert_eq!(sync_codex_sidebar_usage_file(&db, &path)?.imported, 1);

        let conn = lock_conn!(db.conn);
        let row: (i64, i64, Option<i64>, Option<i64>) = conn.query_row(
            "SELECT reasoning_output_tokens, latency_ms, first_token_ms, duration_ms
               FROM proxy_request_logs
              WHERE request_id = ?1",
            [session_request_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        assert_eq!(row, (50, 0, Some(700), Some(4_200)));
        let sidebar_rows: i64 = conn.query_row(
            "SELECT COUNT(*) FROM proxy_request_logs WHERE data_source = 'codex_sidebar'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(sidebar_rows, 0);
        Ok(())
    }

    #[test]
    fn sidebar_turn_timing_does_not_replace_proxy_request_timing() -> Result<(), AppError> {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sidebar.jsonl");
        let event_id = "codex_sidebar:usage-v1:thread-side:turn-side:1";
        let proxy_request_id = "proxy-request-1";
        let db = Database::memory()?;
        {
            let conn = lock_conn!(db.conn);
            conn.execute(
                "INSERT INTO proxy_request_logs (
                    request_id, provider_id, app_type, model,
                    input_tokens, output_tokens, reasoning_output_tokens,
                    cache_read_tokens, cache_creation_tokens,
                    latency_ms, first_token_ms, duration_ms, status_code,
                    session_id, created_at, data_source
                 ) VALUES (?1, 'provider', 'codex', 'gpt-5.6-sol',
                    1200, 90, 0, 100, 5, 1250, 300, 1250, 200,
                    'thread-side', 1800000000, 'proxy')",
                [proxy_request_id],
            )?;
        }

        append_value(&path, &with_estimate(event(event_id, 1200, 90, 50), 1700));
        assert_eq!(sync_codex_sidebar_usage_file(&db, &path)?.imported, 0);
        append_value(&path, &timing_event(event_id, 4_200, 700));
        assert_eq!(sync_codex_sidebar_usage_file(&db, &path)?.imported, 1);

        let conn = lock_conn!(db.conn);
        let row: (i64, i64, Option<i64>, Option<i64>) = conn.query_row(
            "SELECT reasoning_output_tokens, latency_ms, first_token_ms, duration_ms
               FROM proxy_request_logs
              WHERE request_id = ?1",
            [proxy_request_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        assert_eq!(row, (50, 1_250, Some(300), Some(1_250)));
        Ok(())
    }

    #[test]
    fn modern_rollout_cache_counts_are_exact_and_request_timing_is_preserved(
    ) -> Result<(), AppError> {
        for cache_write in [0, 5] {
            let db = Database::memory()?;
            let dir = tempdir().unwrap();
            let path = dir.path().join("sidebar.jsonl");
            let event_id = "codex_sidebar:usage-v1:thread-side:turn-side:1";
            {
                let conn = lock_conn!(db.conn);
                conn.execute(
                    "INSERT INTO proxy_request_logs (
                        request_id, provider_id, app_type, model, input_tokens, output_tokens,
                        reasoning_output_tokens, cache_read_tokens, cache_creation_tokens,
                        input_token_semantics, latency_ms, first_token_ms, status_code,
                        session_id, created_at, data_source
                     ) VALUES ('rollout', '_codex_session', 'codex', 'gpt-5.6-sol',
                        1200, 90, 0, 100, ?1, ?2, 1250, 300, 200,
                        'thread-side', 1800000000, 'codex_session')",
                    rusqlite::params![cache_write, INPUT_TOKEN_SEMANTICS_TOTAL],
                )?;
            }
            append_value(&path, &with_estimate(event(event_id, 1200, 90, 50), 1700));
            let result = sync_codex_sidebar_usage_file(&db, &path)?;
            assert_eq!(result.imported, u32::from(cache_write == 0));
            append_value(&path, &timing_event(event_id, 4200, 700));
            sync_codex_sidebar_usage_file(&db, &path)?;
            let conn = lock_conn!(db.conn);
            let timing: (i64, i64, Option<i64>, i64) = conn.query_row(
                "SELECT latency_ms, first_token_ms, duration_ms, reasoning_output_tokens
                 FROM proxy_request_logs WHERE request_id = 'rollout'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
            assert_eq!(
                timing,
                (1250, 300, None, if cache_write == 5 { 50 } else { 0 })
            );
        }
        Ok(())
    }

    #[test]
    fn skips_zero_and_incomplete_events_without_estimation() -> Result<(), AppError> {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sidebar.jsonl");
        let mut zero = event("codex_sidebar:usage-v1:thread-side:turn-side:1", 0, 0, 0);
        zero["usage"]["cachedInputTokens"] = serde_json::json!(0);
        zero["usage"]["cacheWriteInputTokens"] = serde_json::json!(0);
        append_value(&path, &zero);
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        write!(file, "{{\"schemaVersion\":1").unwrap();

        let db = Database::memory()?;
        let first = sync_codex_sidebar_usage_file(&db, &path)?;
        assert_eq!(first.imported, 0);
        assert_eq!(first.skipped, 1);

        writeln!(file, ",\"eventId\":\"broken\"}}").unwrap();
        drop(file);
        let second = sync_codex_sidebar_usage_file(&db, &path)?;
        assert_eq!(second.imported, 0);
        assert_eq!(second.skipped, 1);
        Ok(())
    }

    #[test]
    fn matching_proxy_wins_and_receives_reasoning_count() -> Result<(), AppError> {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sidebar.jsonl");
        append_value(
            &path,
            &event(
                "codex_sidebar:usage-v1:thread-side:turn-side:1",
                1000,
                80,
                40,
            ),
        );
        let db = Database::memory()?;
        {
            let conn = lock_conn!(db.conn);
            conn.execute(
                "INSERT INTO proxy_request_logs (
                    request_id, provider_id, app_type, model,
                    input_tokens, output_tokens, reasoning_output_tokens,
                    cache_read_tokens, cache_creation_tokens,
                    latency_ms, status_code, created_at, data_source
                 ) VALUES (?1, ?2, 'codex', 'gpt-5.6-sol', 1000, 80, 0, 100, 5,
                           0, 200, 1800000000, 'proxy')",
                rusqlite::params!["proxy-response", "provider"],
            )?;
        }

        let result = sync_codex_sidebar_usage_file(&db, &path)?;
        assert_eq!(result.imported, 0);
        let conn = lock_conn!(db.conn);
        let row: (i64, i64) = conn.query_row(
            "SELECT COUNT(*), MAX(reasoning_output_tokens) FROM proxy_request_logs",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(row, (1, 40));
        Ok(())
    }

    #[test]
    fn matching_codex_session_wins_and_receives_reasoning_count() -> Result<(), AppError> {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sidebar.jsonl");
        append_value(
            &path,
            &event(
                "codex_sidebar:usage-v1:thread-side:turn-side:1",
                1000,
                80,
                40,
            ),
        );
        let db = Database::memory()?;
        {
            let conn = lock_conn!(db.conn);
            conn.execute(
                "INSERT INTO proxy_request_logs (
                    request_id, provider_id, app_type, model,
                    input_tokens, output_tokens, reasoning_output_tokens,
                    cache_read_tokens, cache_creation_tokens,
                    latency_ms, status_code, session_id, created_at, data_source
                 ) VALUES (?1, '_codex_session', 'codex', 'gpt-5.6-sol',
                           1000, 80, 0, 100, 0, 0, 200, 'thread-side',
                           1800000000, 'codex_session')",
                rusqlite::params!["codex_session:thread-v1:thread-side:1"],
            )?;
        }

        let result = sync_codex_sidebar_usage_file(&db, &path)?;
        assert_eq!(result.imported, 0);
        let conn = lock_conn!(db.conn);
        let row: (i64, i64, i64) = conn.query_row(
            "SELECT COUNT(*),
                    SUM(CASE WHEN data_source = 'codex_sidebar' THEN 1 ELSE 0 END),
                    MAX(reasoning_output_tokens)
               FROM proxy_request_logs",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(row, (1, 0, 40));
        Ok(())
    }
}
