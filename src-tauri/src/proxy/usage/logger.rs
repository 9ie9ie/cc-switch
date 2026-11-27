//! Usage Logger - 记录 API 请求使用情况

use super::calculator::{CostBreakdown, CostCalculator, ModelPricing};
use super::parser::TokenUsage;
use crate::app_config::AppType;
use crate::database::{Database, PRICING_SOURCE_REQUEST, PRICING_SOURCE_RESPONSE};
use crate::error::AppError;
use crate::services::codex_request_tier::{
    effective_cost_multiplier, fill_missing_tier, normalize_requested_tier,
};
use crate::services::sql_helpers::{INPUT_TOKEN_SEMANTICS_FRESH, INPUT_TOKEN_SEMANTICS_TOTAL};
use crate::services::usage_stats::is_placeholder_pricing_model;
use rusqlite::OptionalExtension;
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

/// `proxy_request_logs.error_message` 的字符数上限。上游错误体（中转站整页
/// HTML、长 JSON）原样入库时，高频报错能把库撑到数 GB（#6706）。按字符而非
/// 字节截断，不会切坏 UTF-8；取值与 Pi 会话导入的 errorMessage 上限一致。
pub(crate) const MAX_ERROR_MESSAGE_CHARS: usize = 4096;

/// 保留错误信息的前 `MAX_ERROR_MESSAGE_CHARS` 个字符：状态行、错误码和
/// 错误描述都在开头，定位问题足够。
fn bound_error_message(message: &str) -> &str {
    match message.char_indices().nth(MAX_ERROR_MESSAGE_CHARS) {
        Some((byte_index, _)) => &message[..byte_index],
        None => message,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct UsageSemantic {
    app_type: String,
    provider_id: String,
    model: String,
    session_id: Option<String>,
    has_error_message: bool,
    input_token_semantics: i64,
    input_tokens: u32,
    output_tokens: u32,
    reasoning_output_tokens: u32,
    cache_read_tokens: u32,
    cache_creation_tokens: u32,
    status_code: u16,
}

impl UsageSemantic {
    fn from_log(log: &RequestLog, input_token_semantics: i64) -> Self {
        Self {
            app_type: log.app_type.clone(),
            provider_id: log.provider_id.clone(),
            model: log.model.clone(),
            session_id: log.session_id.clone(),
            has_error_message: log.error_message.is_some(),
            input_token_semantics,
            input_tokens: log.usage.input_tokens,
            output_tokens: log.usage.output_tokens,
            reasoning_output_tokens: log.usage.reasoning_output_tokens,
            cache_read_tokens: log.usage.cache_read_tokens,
            cache_creation_tokens: log.usage.cache_creation_tokens,
            status_code: log.status_code,
        }
    }

    fn sha256(&self) -> String {
        // Reasoning and requested tier can arrive on replay, so neither belongs in the id.
        let encoded = serde_json::to_vec(&(
            &self.app_type,
            &self.provider_id,
            &self.model,
            self.input_token_semantics,
            self.input_tokens,
            self.output_tokens,
            self.cache_read_tokens,
            self.cache_creation_tokens,
            self.status_code,
        ))
        .expect("usage semantic tuple is serializable");
        Sha256::digest(encoded)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn matches_except_reasoning(&self, other: &Self) -> bool {
        self.app_type == other.app_type
            && self.provider_id == other.provider_id
            && self.model == other.model
            && self.same_usage_and_status(other)
    }

    fn same_usage_and_status(&self, other: &Self) -> bool {
        self.input_token_semantics == other.input_token_semantics
            && self.input_tokens == other.input_tokens
            && self.output_tokens == other.output_tokens
            && self.cache_read_tokens == other.cache_read_tokens
            && self.cache_creation_tokens == other.cache_creation_tokens
            && self.status_code == other.status_code
    }
}

/// 请求日志
#[derive(Debug, Clone)]
pub struct RequestLog {
    pub request_id: String,
    pub provider_id: String,
    pub app_type: String,
    pub model: String,
    pub request_model: String,
    pub requested_service_tier: Option<&'static str>,
    /// 写入时实际用于计价的模型名（pricing_model_source 解析后的结果）。
    /// 落库供回填使用：缺价行补价后必须按写入时的基准重算，而不是
    /// 用 model/request_model 猜——路由接管下三者可能各不相同。
    /// 错误行（未计价）为空字符串。
    pub pricing_model: String,
    pub usage: TokenUsage,
    pub cost: Option<CostBreakdown>,
    pub latency_ms: u64,
    pub first_token_ms: Option<u64>,
    pub status_code: u16,
    pub error_message: Option<String>,
    pub session_id: Option<String>,
    /// 供应商类型 (claude, claude_auth, codex, gemini, gemini_cli, openrouter)
    pub provider_type: Option<String>,
    /// 是否为流式请求
    pub is_streaming: bool,
    /// 成本倍数
    pub cost_multiplier: String,
}

/// 使用量记录器
pub struct UsageLogger<'a> {
    db: &'a Database,
}

impl<'a> UsageLogger<'a> {
    pub fn new(db: &'a Database) -> Self {
        Self { db }
    }

    /// 记录成功的请求
    pub fn log_request(&self, log: &RequestLog) -> Result<(), AppError> {
        let conn = crate::database::lock_conn!(self.db.conn);

        let (input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost) =
            if let Some(cost) = &log.cost {
                (
                    cost.input_cost.to_string(),
                    cost.output_cost.to_string(),
                    cost.cache_read_cost.to_string(),
                    cost.cache_creation_cost.to_string(),
                    cost.total_cost.to_string(),
                )
            } else {
                (
                    "0".to_string(),
                    "0".to_string(),
                    "0".to_string(),
                    "0".to_string(),
                    "0".to_string(),
                )
            };

        let created_at = chrono::Utc::now().timestamp();
        let input_token_semantics =
            if crate::services::sql_helpers::is_cache_inclusive_app(log.app_type.as_str()) {
                INPUT_TOKEN_SEMANTICS_TOTAL
            } else {
                INPUT_TOKEN_SEMANTICS_FRESH
            };
        let semantic = UsageSemantic::from_log(log, input_token_semantics);
        let existing = Self::load_existing_semantic(&conn, &log.request_id)?;
        let mut reasoning_output_tokens = semantic.reasoning_output_tokens;

        let (request_id, replace_session_log, collision) = match existing {
            None => (log.request_id.clone(), false, false),
            Some((Some(source), recorded))
                if matches!(source.as_str(), "codex_session" | "codex_sidebar")
                    && recorded.app_type == "codex"
                    && semantic.app_type == "codex"
                    && recorded.session_id == semantic.session_id
                    && recorded.model.eq_ignore_ascii_case(&semantic.model)
                    && recorded.same_usage_and_status(&semantic) =>
            {
                // Exact request id and matching usage, not a nearby session fingerprint.
                // Keep the original source (sidebar mappings depend on it) and its price.
                return Self::merge_replay_metadata(&conn, &log.request_id, &recorded, log);
            }
            Some((data_source, existing_semantic))
                if data_source.as_deref() == Some("session_log") =>
            {
                // A late proxy record must not erase explicit session metadata
                // when both sources describe the same token usage.
                if existing_semantic
                    .model
                    .eq_ignore_ascii_case(&semantic.model)
                    && existing_semantic.same_usage_and_status(&semantic)
                {
                    reasoning_output_tokens =
                        reasoning_output_tokens.max(existing_semantic.reasoning_output_tokens);
                }
                (log.request_id.clone(), true, false)
            }
            Some((data_source, existing_semantic))
                if data_source.as_deref().unwrap_or("proxy") == "proxy"
                    && existing_semantic.matches_except_reasoning(&semantic) =>
            {
                return Self::merge_replay_metadata(
                    &conn,
                    &log.request_id,
                    &existing_semantic,
                    log,
                );
            }
            Some(_) => {
                let fallback = format!("{}:collision:{}", log.request_id, semantic.sha256());
                if let Some((data_source, existing_semantic)) =
                    Self::load_existing_semantic(&conn, &fallback)?
                {
                    if data_source.as_deref().unwrap_or("proxy") == "proxy"
                        && existing_semantic.matches_except_reasoning(&semantic)
                    {
                        return Self::merge_replay_metadata(
                            &conn,
                            &fallback,
                            &existing_semantic,
                            log,
                        );
                    }
                    return Err(AppError::Database(format!(
                        "usage collision fallback 主键发生 SHA-256 冲突: {fallback}"
                    )));
                }
                (fallback, false, true)
            }
        };

        let insert_verb = if replace_session_log {
            "INSERT OR REPLACE"
        } else {
            "INSERT OR IGNORE"
        };
        let error_message = log.error_message.as_deref().map(bound_error_message);
        let sql = format!(
            "{insert_verb} INTO proxy_request_logs (
                request_id, provider_id, app_type, model, request_model, pricing_model,
                input_tokens, output_tokens, reasoning_output_tokens, cache_read_tokens, cache_creation_tokens,
                input_token_semantics,
                input_cost_usd, output_cost_usd, cache_read_cost_usd, cache_creation_cost_usd, total_cost_usd,
                latency_ms, first_token_ms, status_code, error_message, session_id,
                provider_type, is_streaming, cost_multiplier, created_at, requested_service_tier
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27)"
        );
        let affected_rows = conn
            .execute(
                &sql,
                rusqlite::params![
                    request_id,
                    log.provider_id,
                    log.app_type,
                    log.model,
                    log.request_model,
                    log.pricing_model,
                    log.usage.input_tokens,
                    log.usage.output_tokens,
                    reasoning_output_tokens,
                    log.usage.cache_read_tokens,
                    log.usage.cache_creation_tokens,
                    input_token_semantics,
                    input_cost,
                    output_cost,
                    cache_read_cost,
                    cache_creation_cost,
                    total_cost,
                    log.latency_ms as i64,
                    log.first_token_ms.map(|v| v as i64),
                    log.status_code as i64,
                    error_message,
                    log.session_id,
                    log.provider_type,
                    log.is_streaming as i64,
                    log.cost_multiplier,
                    created_at,
                    log.requested_service_tier,
                ],
            )
            .map_err(|e| AppError::Database(format!("记录请求日志失败: {e}")))?;

        if affected_rows > 0 {
            if collision {
                log::warn!(
                    "usage request_id collision: primary={}, fallback={request_id}",
                    log.request_id
                );
            }
            crate::usage_events::notify_log_recorded();
        }

        Ok(())
    }

    fn merge_replay_metadata(
        conn: &rusqlite::Connection,
        request_id: &str,
        existing: &UsageSemantic,
        log: &RequestLog,
    ) -> Result<(), AppError> {
        let merged = existing
            .reasoning_output_tokens
            .max(log.usage.reasoning_output_tokens);
        let mut changed = merged != existing.reasoning_output_tokens;
        if changed {
            conn.execute(
                "UPDATE proxy_request_logs SET reasoning_output_tokens = ?2 WHERE request_id = ?1",
                rusqlite::params![request_id, merged],
            )
            .map_err(|error| AppError::Database(format!("更新 reasoning token 失败: {error}")))?;
        }

        // A replay can supply a missing tier, but not a new price or provider multiplier.
        if let Some(tier) = log.requested_service_tier {
            if existing.has_error_message && merged == 0 && !log.usage.has_billable_tokens() {
                // log_error_with_context records no usage or estimate.
                changed |= conn.execute(
                    "UPDATE proxy_request_logs SET requested_service_tier = ?2
                     WHERE request_id = ?1 AND app_type = 'codex' AND requested_service_tier IS NULL",
                    rusqlite::params![request_id, tier],
                )? > 0;
            } else if fill_missing_tier(conn, request_id, Some(tier))? {
                return Ok(()); // The shared writer already notified.
            }
        }
        if changed {
            crate::usage_events::notify_log_recorded();
        }
        Ok(())
    }

    fn load_existing_semantic(
        conn: &rusqlite::Connection,
        request_id: &str,
    ) -> Result<Option<(Option<String>, UsageSemantic)>, AppError> {
        conn.query_row(
            "SELECT data_source, app_type, provider_id, model, input_token_semantics,
                    input_tokens, output_tokens, reasoning_output_tokens, cache_read_tokens,
                    cache_creation_tokens, status_code, session_id, error_message IS NOT NULL
             FROM proxy_request_logs WHERE request_id = ?1",
            [request_id],
            |row| {
                Ok((
                    row.get(0)?,
                    UsageSemantic {
                        app_type: row.get(1)?,
                        provider_id: row.get(2)?,
                        model: row.get(3)?,
                        input_token_semantics: row.get(4)?,
                        input_tokens: row.get::<_, i64>(5)? as u32,
                        output_tokens: row.get::<_, i64>(6)? as u32,
                        reasoning_output_tokens: row.get::<_, i64>(7)? as u32,
                        cache_read_tokens: row.get::<_, i64>(8)? as u32,
                        cache_creation_tokens: row.get::<_, i64>(9)? as u32,
                        status_code: row.get::<_, i64>(10)? as u16,
                        session_id: row.get(11)?,
                        has_error_message: row.get(12)?,
                    },
                ))
            },
        )
        .optional()
        .map_err(|error| AppError::Database(format!("查询 usage request_id 失败: {error}")))
    }

    /// 记录失败的请求（带请求上下文）
    ///
    /// `model` 是发往上游的模型名，`request_model` 是客户端请求里的原名（没映射时两者相同）。
    #[allow(clippy::too_many_arguments)]
    pub fn log_error_with_context(
        &self,
        request_id: String,
        provider_id: String,
        app_type: String,
        model: String,
        request_model: String,
        status_code: u16,
        error_message: String,
        latency_ms: u64,
        is_streaming: bool,
        session_id: Option<String>,
        provider_type: Option<String>,
        requested_service_tier: Option<&str>,
    ) -> Result<(), AppError> {
        let requested_service_tier = requested_service_tier
            .filter(|_| app_type == "codex")
            .and_then(normalize_requested_tier);
        let log = RequestLog {
            request_id,
            provider_id,
            app_type,
            model,
            request_model,
            requested_service_tier,
            // 错误行未经过计价，留空（回填的 has_usage 闸门也不会碰全 0 行）
            pricing_model: String::new(),
            usage: TokenUsage::default(),
            cost: None,
            latency_ms,
            first_token_ms: None,
            status_code,
            error_message: Some(error_message),
            session_id,
            provider_type,
            is_streaming,
            cost_multiplier: "1.0".to_string(),
        };

        self.log_request(&log)
    }

    /// 获取模型定价
    pub fn get_model_pricing(&self, model_id: &str) -> Result<Option<ModelPricing>, AppError> {
        self.db.cached_model_pricing(model_id)
    }

    /// 获取计费模式来源（按请求模型 / 按返回模型），只读应用级全局配置
    pub fn resolve_pricing_model_source(&self, app_type: &str) -> String {
        // Claude Desktop 网关没有独立的全局计费配置（proxy_config 的 CHECK 不含
        // claude-desktop），继承 claude 的设置。
        let default_app_type = match app_type.parse::<AppType>() {
            Ok(AppType::ClaudeDesktop) => AppType::Claude,
            Ok(app) => app,
            // 不认识的应用没有 proxy_config 行，和查不到行一样按返回模型计费。
            Err(_) => return PRICING_SOURCE_RESPONSE.to_string(),
        };
        match self.db.get_pricing_model_source_sync(&default_app_type) {
            Ok(value) if value == PRICING_SOURCE_RESPONSE || value == PRICING_SOURCE_REQUEST => {
                value
            }
            Ok(value) => {
                log::warn!("[USG-003] 计费模式无效 (app_type={app_type}): {value}");
                PRICING_SOURCE_RESPONSE.to_string()
            }
            Err(e) => {
                log::warn!("[USG-003] 获取计费模式失败 (app_type={app_type}): {e}");
                PRICING_SOURCE_RESPONSE.to_string()
            }
        }
    }

    /// 计算并记录请求
    #[allow(clippy::too_many_arguments)]
    pub fn log_with_calculation(
        &self,
        request_id: String,
        provider_id: String,
        multiplier: Decimal,
        requested_service_tier: Option<&str>,
        app_type: String,
        model: String,
        request_model: String,
        pricing_model: String,
        usage: TokenUsage,
        latency_ms: u64,
        first_token_ms: Option<u64>,
        status_code: u16,
        session_id: Option<String>,
        provider_type: Option<String>,
        is_streaming: bool,
    ) -> Result<(), AppError> {
        let pricing = self.get_model_pricing(&pricing_model)?;

        let has_usage = usage.input_tokens > 0
            || usage.output_tokens > 0
            || usage.reasoning_output_tokens > 0
            || usage.cache_read_tokens > 0
            || usage.cache_creation_tokens > 0;

        if pricing.is_none() && has_usage && !is_placeholder_pricing_model(&pricing_model) {
            log::warn!("[USG-002] 模型定价未找到，成本将记录为 0: {pricing_model}");
        }

        let requested_service_tier = requested_service_tier
            .filter(|_| app_type == "codex")
            .and_then(normalize_requested_tier);
        let multiplier = effective_cost_multiplier(multiplier, requested_service_tier);
        let cost =
            CostCalculator::try_calculate_for_app(&app_type, &usage, pricing.as_ref(), multiplier);

        let log = RequestLog {
            request_id,
            provider_id,
            app_type,
            model,
            request_model,
            requested_service_tier,
            pricing_model,
            usage,
            cost,
            latency_ms,
            first_token_ms,
            status_code,
            error_message: None,
            session_id,
            provider_type,
            is_streaming,
            cost_multiplier: multiplier.normalize().to_string(),
        };

        self.log_request(&log)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn billing_multiplier_applies_to_all_models_and_preserves_history() -> Result<(), AppError> {
        let db = Database::memory()?;
        {
            let conn = crate::database::lock_conn!(db.conn);
            conn.execute_batch(r#"INSERT INTO providers (id, app_type, name, settings_config, meta)
              VALUES ('discount', 'claude', 'Discount', '{}', '{"billingMultiplier":"0.5","costMultiplier":"9"}'),
                     ('discount', 'codex', 'Other app', '{}', '{}');
              INSERT INTO model_pricing (model_id, display_name, input_cost_per_million, output_cost_per_million)
              VALUES ('billing-a', 'A', '2', '10'), ('billing-b', 'B', '4', '20');"#)?;
        }
        let logger = UsageLogger::new(&db);
        for (id, app, model) in [
            ("first", "claude", "billing-a"),
            ("second", "claude", "billing-b"),
            ("other", "codex", "billing-a"),
            ("missing", "claude", "billing-missing"),
        ] {
            logger.log_with_calculation(
                id.into(),
                "discount".into(),
                crate::provider::billing_multiplier(
                    &db.get_provider_by_id("discount", &app.parse::<AppType>().unwrap())?
                        .unwrap(),
                ),
                None,
                app.into(),
                model.into(),
                model.into(),
                model.into(),
                TokenUsage {
                    input_tokens: 1000000,
                    ..Default::default()
                },
                1,
                None,
                200,
                None,
                None,
                false,
            )?;
        }
        {
            let conn = crate::database::lock_conn!(db.conn);
            for (id, expected) in [
                ("first", "1.000000"),
                ("second", "2.000000"),
                ("other", "2.000000"),
            ] {
                let total: String = conn.query_row(
                    "SELECT total_cost_usd FROM proxy_request_logs WHERE request_id=?1",
                    [id],
                    |r| r.get(0),
                )?;
                assert_eq!(
                    total.parse::<Decimal>().unwrap(),
                    expected.parse::<Decimal>().unwrap()
                );
            }
            let stored: String = conn.query_row(
                "SELECT cost_multiplier FROM proxy_request_logs WHERE request_id='missing'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(stored, "0.5");
            conn.execute(
                "UPDATE providers SET meta='{}' WHERE id='discount' AND app_type='claude'",
                [],
            )?;
            let old: String = conn.query_row(
                "SELECT cost_multiplier FROM proxy_request_logs WHERE request_id='first'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(old, "0.5");
        }
        logger.log_with_calculation(
            "reset".into(),
            "discount".into(),
            Decimal::ONE,
            None,
            "claude".into(),
            "billing-a".into(),
            "billing-a".into(),
            "billing-a".into(),
            TokenUsage {
                input_tokens: 1000000,
                ..Default::default()
            },
            1,
            None,
            200,
            None,
            None,
            true,
        )?;
        let conn = crate::database::lock_conn!(db.conn);
        let stored: String = conn.query_row(
            "SELECT cost_multiplier FROM proxy_request_logs WHERE request_id='reset'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(stored, "1");
        Ok(())
    }

    #[test]
    fn billing_multiplier_validates_decimal_bounds() {
        for raw in ["-1", "NaN", "inf", "1001", "abc", "", "1e2"] {
            assert!(
                crate::provider::parse_billing_multiplier(raw).is_err(),
                "{raw}"
            );
        }
        for raw in ["0", "0.5", "1", "1.5", "1000"] {
            assert!(
                crate::provider::parse_billing_multiplier(raw).is_ok(),
                "{raw}"
            );
        }
    }

    fn request_log(request_id: &str, input_tokens: u32) -> RequestLog {
        RequestLog {
            request_id: request_id.to_string(),
            provider_id: "provider-1".to_string(),
            app_type: "codex".to_string(),
            model: "gpt-5.6".to_string(),
            request_model: "gpt-5.6".to_string(),
            requested_service_tier: None,
            pricing_model: "gpt-5.6".to_string(),
            usage: TokenUsage {
                input_tokens,
                output_tokens: 5,
                reasoning_output_tokens: 0,
                cache_read_tokens: 2,
                cache_creation_tokens: 0,
                cache_creation_1h_tokens: 0,
                model: None,
                message_id: Some("resp-1".to_string()),
            },
            cost: None,
            latency_ms: 10,
            first_token_ms: Some(2),
            status_code: 200,
            error_message: None,
            session_id: None,
            provider_type: Some("codex".to_string()),
            is_streaming: true,
            cost_multiplier: "1".to_string(),
        }
    }

    #[test]
    fn test_log_request() -> Result<(), AppError> {
        let db = Database::memory()?;

        // 插入测试定价
        {
            let conn = crate::database::lock_conn!(db.conn);
            conn.execute(
                "INSERT INTO model_pricing (model_id, display_name, input_cost_per_million, output_cost_per_million)
                 VALUES ('test-model', 'Test Model', '3.0', '15.0')",
                [],
            )
            .unwrap();
        }

        let logger = UsageLogger::new(&db);

        let usage = TokenUsage {
            input_tokens: 1000,
            output_tokens: 500,
            reasoning_output_tokens: 516,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            cache_creation_1h_tokens: 0,
            model: None,
            message_id: None,
        };

        logger.log_with_calculation(
            "req-123".to_string(),
            "provider-1".to_string(),
            Decimal::ONE,
            None,
            "codex".to_string(),
            "test-model".to_string(),
            "req-model".to_string(),
            "test-model".to_string(),
            usage,
            100,
            None,
            200,
            None,
            Some("codex".to_string()),
            false,
        )?;

        // 验证记录已插入
        let conn = crate::database::lock_conn!(db.conn);
        let (count, request_model, reasoning_tokens): (i64, String, i64) = conn
            .query_row(
                "SELECT COUNT(*), request_model, reasoning_output_tokens
                 FROM proxy_request_logs WHERE request_id = 'req-123'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        assert_eq!(count, 1);
        assert_eq!(request_model, "req-model");
        assert_eq!(reasoning_tokens, 516);
        Ok(())
    }

    #[test]
    fn identical_replay_writes_and_notifies_once() -> Result<(), AppError> {
        let db = Database::memory()?;
        let logger = UsageLogger::new(&db);
        crate::usage_events::take_test_notify_count();
        let log = request_log("stable-id", 10);

        logger.log_request(&log)?;
        logger.log_request(&log)?;

        let conn = crate::database::lock_conn!(db.conn);
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM proxy_request_logs WHERE request_id = 'stable-id'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(count, 1);
        assert_eq!(crate::usage_events::take_test_notify_count(), 1);
        Ok(())
    }

    #[test]
    fn requested_tier_replay_preserves_original_multiplier_and_price() -> Result<(), AppError> {
        let db = Database::memory()?;
        {
            let conn = crate::database::lock_conn!(db.conn);
            conn.execute(
                "INSERT INTO model_pricing (
                model_id, display_name, input_cost_per_million, output_cost_per_million
            ) VALUES ('replay-model', 'Replay', '4', '0')",
                [],
            )?;
        }
        let logger = UsageLogger::new(&db);
        let write = |id: &str, tier: Option<&str>, multiplier, input_tokens| {
            logger.log_with_calculation(
                id.into(),
                "provider".into(),
                multiplier,
                tier,
                "codex".into(),
                "replay-model".into(),
                "replay-model".into(),
                "replay-model".into(),
                TokenUsage {
                    input_tokens,
                    ..Default::default()
                },
                10,
                None,
                200,
                Some("thread".into()),
                None,
                false,
            )
        };
        let base = Decimal::new(125, 2);
        for source in ["proxy", "codex_session", "codex_sidebar"] {
            for first_tier in [None, Some("priority")] {
                let id = format!("{source}:{first_tier:?}");
                write(&id, first_tier, base, 1_000_000)?;
                if source != "proxy" {
                    let conn = crate::database::lock_conn!(db.conn);
                    conn.execute(
                        "UPDATE proxy_request_logs SET data_source = ?2, provider_id = '_import'
                                  WHERE request_id = ?1",
                        [&id, source],
                    )?;
                }
                for replay in [None, Some("fast"), Some("priority"), None] {
                    write(&id, replay, Decimal::from(9), 1_000_000)?;
                }
                let conn = crate::database::lock_conn!(db.conn);
                let (tier, m, input, total, stored_source): (String, String, String, String, String) =
                    conn.query_row("SELECT requested_service_tier, cost_multiplier, input_cost_usd,
                                           total_cost_usd, data_source FROM proxy_request_logs WHERE request_id = ?1",
                                   [&id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?;
                assert_eq!(tier, "fast");
                assert_eq!(m.parse::<Decimal>().unwrap(), Decimal::new(25, 1));
                assert_eq!(input.parse::<Decimal>().unwrap(), Decimal::from(4));
                assert_eq!(total.parse::<Decimal>().unwrap(), Decimal::TEN);
                assert_eq!(stored_source, source);
            }
        }
        let count: usize = crate::database::lock_conn!(db.conn).query_row(
            "SELECT COUNT(*) FROM proxy_request_logs",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(count, 6);

        // The same upstream id with different usage lands on its own fallback row.
        write("collision", None, base, 1_000_000)?;
        write("collision", None, base, 500_000)?;
        write("collision", Some("priority"), Decimal::from(9), 500_000)?;
        write("collision", None, Decimal::ONE, 500_000)?;
        let conn = crate::database::lock_conn!(db.conn);
        let rows = conn
            .prepare(
                "SELECT requested_service_tier, total_cost_usd FROM proxy_request_logs
             WHERE request_id LIKE 'collision%' ORDER BY input_tokens DESC",
            )?
            .query_map([], |r| {
                Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, None);
        assert_eq!(rows[1].0.as_deref(), Some("fast"));
        assert!(rows
            .iter()
            .all(|(_, cost)| cost.parse::<Decimal>().unwrap() == Decimal::from(5)));
        Ok(())
    }

    #[test]
    fn requested_tier_prices_reported_usage_regardless_of_http_status() -> Result<(), AppError> {
        let db = Database::memory()?;
        {
            let conn = crate::database::lock_conn!(db.conn);
            conn.execute("INSERT INTO model_pricing (model_id, display_name, input_cost_per_million,
                output_cost_per_million, cache_read_cost_per_million) VALUES ('priced-tier', 'Tier', '2', '8', '1')", [])?;
        }
        let logger = UsageLogger::new(&db);
        let base = Decimal::new(125, 2);
        for status in [200, 429, 502] {
            for first_tier in [None, Some("priority")] {
                let id = format!("priced:{status}:{first_tier:?}");
                let mut known_fast = false;
                for (tier, provider_multiplier) in [
                    (first_tier, base),
                    (Some("priority"), Decimal::from(9)),
                    (None, Decimal::ONE),
                ] {
                    logger.log_with_calculation(
                        id.clone(),
                        "p".into(),
                        provider_multiplier,
                        tier,
                        "codex".into(),
                        "priced-tier".into(),
                        "priced-tier".into(),
                        "priced-tier".into(),
                        TokenUsage {
                            input_tokens: 1_000_000,
                            output_tokens: 250_000,
                            cache_read_tokens: 250_000,
                            reasoning_output_tokens: 100_000,
                            ..Default::default()
                        },
                        5,
                        None,
                        status,
                        None,
                        None,
                        false,
                    )?;
                    known_fast |= tier.is_some();
                    let conn = crate::database::lock_conn!(db.conn);
                    let (stored, multiplier, total, input, output, cache): (Option<String>, String, String, String, String, String) =
                        conn.query_row("SELECT requested_service_tier, cost_multiplier, total_cost_usd,
                            input_cost_usd, output_cost_usd, cache_read_cost_usd FROM proxy_request_logs WHERE request_id = ?1",
                            [&id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?;
                    let expected = if known_fast {
                        Decimal::new(25, 1)
                    } else {
                        base
                    };
                    assert_eq!(stored.as_deref(), known_fast.then_some("fast"), "{id}");
                    assert_eq!(multiplier.parse::<Decimal>().unwrap(), expected, "{id}");
                    assert_eq!(
                        total.parse::<Decimal>().unwrap(),
                        Decimal::new(375, 2) * expected,
                        "{id}"
                    );
                    assert_eq!(
                        [input, output, cache].map(|s| s.parse::<Decimal>().unwrap()),
                        [Decimal::new(15, 1), Decimal::from(2), Decimal::new(25, 2)]
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn requested_tier_without_pricing_and_on_errors() -> Result<(), AppError> {
        let db = Database::memory()?;
        let logger = UsageLogger::new(&db);
        for (id, app, raw, status, expected, multiplier) in [
            ("unpriced", "codex", "priority", 200, Some("fast"), "0.5"),
            ("unknown", "codex", "unrecognized", 200, None, "0.25"),
            ("normal", "codex", "standard", 200, Some("default"), "0.25"),
            ("other", "claude", "fast", 200, None, "0.25"),
            ("bad-status", "codex", "fast", 429, Some("fast"), "0.5"),
        ] {
            logger.log_with_calculation(
                id.into(),
                "p".into(),
                Decimal::new(25, 2),
                Some(raw),
                app.into(),
                "no-price".into(),
                "no-price".into(),
                "no-price".into(),
                TokenUsage {
                    input_tokens: 100,
                    ..Default::default()
                },
                5,
                None,
                status,
                None,
                None,
                false,
            )?;
            let conn = crate::database::lock_conn!(db.conn);
            let (tier, m, total): (Option<String>, String, String) = conn.query_row(
                "SELECT requested_service_tier, cost_multiplier, total_cost_usd FROM proxy_request_logs WHERE request_id=?1",
                [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            assert_eq!(
                (tier.as_deref(), m.as_str(), total.as_str()),
                (expected, multiplier, "0"),
                "{id}"
            );
        }
        for (id, tiers) in [
            ("direct-error", [Some("priority"), None]),
            ("replayed-error", [None, Some("fast")]),
        ] {
            for tier in tiers {
                logger.log_error_with_context(
                    id.into(),
                    "p".into(),
                    "codex".into(),
                    "mapped-model".into(),
                    "request-model".into(),
                    502,
                    "upstream".into(),
                    5,
                    true,
                    None,
                    None,
                    tier,
                )?;
            }
            let conn = crate::database::lock_conn!(db.conn);
            let row: (String, String, String, String) = conn.query_row(
                "SELECT requested_service_tier, cost_multiplier, total_cost_usd, pricing_model
                 FROM proxy_request_logs WHERE request_id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            assert_eq!(
                row,
                ("fast".into(), "1.0".into(), "0".into(), String::new())
            );
        }
        Ok(())
    }

    #[test]
    fn reasoning_metadata_enrichment_updates_without_duplicate() -> Result<(), AppError> {
        let db = Database::memory()?;
        let logger = UsageLogger::new(&db);
        crate::usage_events::take_test_notify_count();
        let first = request_log("reasoning-enrichment", 10);
        let mut enriched = first.clone();
        enriched.usage.reasoning_output_tokens = 516;
        let mut corrected = enriched.clone();
        corrected.usage.reasoning_output_tokens = 1034;

        logger.log_request(&first)?;
        logger.log_request(&enriched)?;
        logger.log_request(&corrected)?;

        let conn = crate::database::lock_conn!(db.conn);
        let (count, reasoning): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), reasoning_output_tokens FROM proxy_request_logs
             WHERE request_id = 'reasoning-enrichment'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(count, 1);
        assert_eq!(reasoning, 1034);
        assert_eq!(crate::usage_events::take_test_notify_count(), 3);
        Ok(())
    }

    #[test]
    fn missing_reasoning_replay_keeps_existing_metadata() -> Result<(), AppError> {
        let db = Database::memory()?;
        let logger = UsageLogger::new(&db);
        crate::usage_events::take_test_notify_count();
        let mut first = request_log("reasoning-preserved", 10);
        first.usage.reasoning_output_tokens = 1034;
        let mut replay = first.clone();
        replay.usage.reasoning_output_tokens = 0;

        logger.log_request(&first)?;
        logger.log_request(&replay)?;

        let conn = crate::database::lock_conn!(db.conn);
        let (count, reasoning): (i64, i64) = conn.query_row(
            "SELECT COUNT(*), reasoning_output_tokens FROM proxy_request_logs
             WHERE request_id = 'reasoning-preserved'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(count, 1);
        assert_eq!(reasoning, 1034);
        assert_eq!(crate::usage_events::take_test_notify_count(), 1);
        Ok(())
    }

    #[test]
    fn proxy_replacement_keeps_reasoning_only_for_matching_session_usage() -> Result<(), AppError> {
        for (output, expected_reasoning) in [(5, 3), (6, 0)] {
            let db = Database::memory()?;
            let logger = UsageLogger::new(&db);
            let mut session = request_log("session:reasoning", 10);
            session.app_type = "claude".to_string();
            session.usage.reasoning_output_tokens = 3;
            logger.log_request(&session)?;
            {
                let conn = crate::database::lock_conn!(db.conn);
                conn.execute(
                    "UPDATE proxy_request_logs SET data_source = 'session_log', provider_id = '_session'",
                    [],
                )?;
            }
            let mut proxy = session.clone();
            proxy.usage.output_tokens = output;
            proxy.usage.reasoning_output_tokens = 0;
            logger.log_request(&proxy)?;
            let conn = crate::database::lock_conn!(db.conn);
            let (count, reasoning, source): (i64, i64, String) = conn.query_row(
                "SELECT COUNT(*), reasoning_output_tokens, data_source FROM proxy_request_logs",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            assert_eq!(count, 1);
            assert_eq!(reasoning, expected_reasoning);
            assert_eq!(source, "proxy");
        }
        Ok(())
    }

    #[test]
    fn semantic_collision_uses_deterministic_idempotent_fallback() -> Result<(), AppError> {
        let db = Database::memory()?;
        let logger = UsageLogger::new(&db);
        crate::usage_events::take_test_notify_count();
        let first = request_log("shared-id", 10);
        let second = request_log("shared-id", 20);

        logger.log_request(&first)?;
        logger.log_request(&second)?;
        logger.log_request(&second)?;

        let conn = crate::database::lock_conn!(db.conn);
        let rows: Vec<(String, i64)> = conn
            .prepare(
                "SELECT request_id, input_tokens FROM proxy_request_logs ORDER BY input_tokens",
            )?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], ("shared-id".to_string(), 10));
        assert!(rows[1].0.starts_with("shared-id:collision:"));
        assert_eq!(rows[1].1, 20);
        assert_eq!(crate::usage_events::take_test_notify_count(), 2);
        Ok(())
    }

    #[test]
    fn only_session_log_primary_rows_may_be_replaced() -> Result<(), AppError> {
        let db = Database::memory()?;
        {
            let conn = crate::database::lock_conn!(db.conn);
            for (request_id, data_source) in [
                ("session-primary", "session_log"),
                ("codex-primary", "codex_session"),
            ] {
                conn.execute(
                    "INSERT INTO proxy_request_logs (
                        request_id, provider_id, app_type, model, input_tokens,
                        output_tokens, cache_read_tokens, cache_creation_tokens,
                        latency_ms, status_code, created_at, data_source
                     ) VALUES (?1, '_session', 'claude', 'old', 1, 1, 0, 0, 0, 200, 1, ?2)",
                    rusqlite::params![request_id, data_source],
                )?;
            }
        }
        let logger = UsageLogger::new(&db);

        let mut session_replacement = request_log("session-primary", 10);
        session_replacement.app_type = "claude".to_string();
        logger.log_request(&session_replacement)?;
        logger.log_request(&request_log("codex-primary", 20))?;

        let conn = crate::database::lock_conn!(db.conn);
        let session_source: String = conn.query_row(
            "SELECT data_source FROM proxy_request_logs WHERE request_id = 'session-primary'",
            [],
            |row| row.get(0),
        )?;
        let codex_input: i64 = conn.query_row(
            "SELECT input_tokens FROM proxy_request_logs WHERE request_id = 'codex-primary'",
            [],
            |row| row.get(0),
        )?;
        let fallback_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM proxy_request_logs
             WHERE request_id LIKE 'codex-primary:collision:%'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(session_source, "proxy");
        assert_eq!(codex_input, 1);
        assert_eq!(fallback_count, 1);
        Ok(())
    }

    #[test]
    fn claude_desktop_proxy_replaces_matching_session_log_row() -> Result<(), AppError> {
        let db = Database::memory()?;
        {
            let conn = crate::database::lock_conn!(db.conn);
            conn.execute(
                "INSERT INTO proxy_request_logs (
                    request_id, provider_id, app_type, model, input_tokens,
                    output_tokens, cache_read_tokens, cache_creation_tokens,
                    latency_ms, status_code, created_at, data_source
                 ) VALUES ('session:msg_desktop', '_session', 'claude',
                    'claude-sonnet-4-5', 10, 5, 2, 1, 0, 200, 1, 'session_log')",
                [],
            )?;
        }

        let usage = TokenUsage {
            input_tokens: 10,
            output_tokens: 5,
            reasoning_output_tokens: 0,
            cache_read_tokens: 2,
            cache_creation_tokens: 1,
            cache_creation_1h_tokens: 0,
            model: Some("claude-sonnet-4-5".to_string()),
            message_id: Some("msg_desktop".to_string()),
        };
        let request_id = usage.dedup_request_id(crate::proxy::usage::parser::dedup_scope_for_app(
            "claude-desktop",
            "desktop-provider",
        ));
        let mut proxy_log = request_log(&request_id, 10);
        proxy_log.provider_id = "desktop-provider".to_string();
        proxy_log.app_type = "claude-desktop".to_string();
        proxy_log.model = "claude-sonnet-4-5".to_string();
        proxy_log.request_model = "claude-sonnet-4-5".to_string();
        proxy_log.pricing_model = "claude-sonnet-4-5".to_string();
        proxy_log.usage = usage;

        UsageLogger::new(&db).log_request(&proxy_log)?;

        let conn = crate::database::lock_conn!(db.conn);
        let (count, source, app_type): (i64, String, String) = conn.query_row(
            "SELECT COUNT(*), data_source, app_type FROM proxy_request_logs
             WHERE request_id = 'session:msg_desktop'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(count, 1);
        assert_eq!(source, "proxy");
        assert_eq!(app_type, "claude-desktop");
        Ok(())
    }

    #[test]
    fn test_log_error() -> Result<(), AppError> {
        let db = Database::memory()?;
        let logger = UsageLogger::new(&db);

        logger.log_error_with_context(
            "req-error".to_string(),
            "provider-1".to_string(),
            "claude".to_string(),
            "unknown-model".to_string(),
            "unknown-model".to_string(),
            500,
            "Internal Server Error".to_string(),
            50,
            false,
            None,
            None,
            None,
        )?;

        // 验证错误记录已插入
        let conn = crate::database::lock_conn!(db.conn);
        let (status, error): (i64, Option<String>) = conn
            .query_row(
                "SELECT status_code, error_message FROM proxy_request_logs WHERE request_id = 'req-error'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, 500);
        assert_eq!(error, Some("Internal Server Error".to_string()));
        Ok(())
    }

    #[test]
    fn bound_error_message_keeps_char_boundaries() {
        assert_eq!(bound_error_message(""), "");
        assert_eq!(bound_error_message("short"), "short");

        let exact = "e".repeat(MAX_ERROR_MESSAGE_CHARS);
        assert_eq!(bound_error_message(&exact), exact);

        // 3 字节（汉）与 4 字节（emoji）字符：按字符计数，截断点落在字符边界
        for unit in ["汉", "🦀"] {
            let long = unit.repeat(MAX_ERROR_MESSAGE_CHARS + 1);
            let bounded = bound_error_message(&long);
            assert_eq!(bounded.chars().count(), MAX_ERROR_MESSAGE_CHARS);
            assert_eq!(bounded, unit.repeat(MAX_ERROR_MESSAGE_CHARS));
        }
    }

    #[test]
    fn log_error_bounds_oversized_error_message() -> Result<(), AppError> {
        let db = Database::memory()?;
        let logger = UsageLogger::new(&db);

        // #6706：中转站返回数 MB 的整页 HTML 报错，不能原样入库
        let prefix = "HTTP 502 Bad Gateway: <html><title>上游错误</title>";
        let body = format!("{prefix}{}", "🦀".repeat(MAX_ERROR_MESSAGE_CHARS * 100));
        logger.log_error_with_context(
            "req-huge-error".to_string(),
            "provider-1".to_string(),
            "claude".to_string(),
            "claude-sonnet-4-5".to_string(),
            "claude-sonnet-4-5".to_string(),
            502,
            body,
            50,
            false,
            None,
            None,
            None,
        )?;

        let conn = crate::database::lock_conn!(db.conn);
        let stored: String = conn.query_row(
            "SELECT error_message FROM proxy_request_logs WHERE request_id = 'req-huge-error'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(stored.chars().count(), MAX_ERROR_MESSAGE_CHARS);
        assert!(stored.starts_with(prefix));
        Ok(())
    }

    #[test]
    fn grokbuild_logs_total_input_token_semantics() -> Result<(), AppError> {
        let db = Database::memory()?;
        let logger = UsageLogger::new(&db);
        let log = RequestLog {
            request_id: "grok-semantics".to_string(),
            provider_id: "grok-provider".to_string(),
            app_type: "grokbuild".to_string(),
            model: "grok-4.5".to_string(),
            request_model: "grok-4.5".to_string(),
            requested_service_tier: None,
            pricing_model: String::new(),
            usage: TokenUsage::default(),
            cost: None,
            latency_ms: 1,
            first_token_ms: None,
            status_code: 200,
            error_message: None,
            session_id: None,
            provider_type: Some("grokbuild".to_string()),
            is_streaming: false,
            cost_multiplier: "1".to_string(),
        };

        logger.log_request(&log)?;

        let conn = crate::database::lock_conn!(db.conn);
        let semantics: i64 = conn.query_row(
            "SELECT input_token_semantics FROM proxy_request_logs WHERE request_id = 'grok-semantics'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(semantics, INPUT_TOKEN_SEMANTICS_TOTAL);
        Ok(())
    }
}
