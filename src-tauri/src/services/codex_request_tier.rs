use std::str::FromStr;

use crate::error::AppError;
use rusqlite::{params, Connection, OptionalExtension};
use rust_decimal::Decimal;

/// The client's selected tier, not the tier served by the upstream.
pub(crate) fn normalize_requested_tier(raw: &str) -> Option<&'static str> {
    match raw.trim() {
        "priority" | "fast" => Some("fast"),
        "standard" | "default" => Some("default"),
        "auto" => Some("auto"),
        "flex" => Some("flex"),
        "scale" => Some("scale"),
        "ultrafast" => Some("ultrafast"),
        _ => None,
    }
}

pub(crate) fn effective_cost_multiplier(base: Decimal, tier: Option<&str>) -> Decimal {
    if tier.and_then(normalize_requested_tier) == Some("fast") {
        base * Decimal::from(2)
    } else {
        base
    }
}

/// Enrich only an identified request, never a nearby row with similar usage.
pub(crate) fn fill_missing_tier(
    conn: &Connection,
    request_id: &str,
    tier: Option<&str>,
) -> Result<bool, AppError> {
    let Some(tier) = tier.and_then(normalize_requested_tier) else {
        return Ok(false);
    };
    let amounts: Option<(String, String)> = conn
        .prepare_cached(
            "SELECT cost_multiplier, total_cost_usd FROM proxy_request_logs
             WHERE request_id = ?1 AND app_type = 'codex' AND requested_service_tier IS NULL",
        )?
        .query_row([request_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let Some((multiplier, total)) = amounts else {
        return Ok(false);
    };
    let (new_multiplier, new_total) = if tier == "fast" {
        // The original amount may include a provider multiplier or historical prices.
        let doubled = |s: &str| Decimal::from_str(s).ok()?.checked_mul(Decimal::from(2));
        let (Some(m), Some(t)) = (doubled(&multiplier), doubled(&total)) else {
            log::warn!("Cannot apply Fast pricing to an invalid stored amount for {request_id}");
            return Ok(false);
        };
        (m.to_string(), t.to_string())
    } else {
        (multiplier.clone(), total.clone())
    };
    let changed = conn
        .prepare_cached(
            "UPDATE proxy_request_logs
         SET requested_service_tier = ?2, cost_multiplier = ?3, total_cost_usd = ?4
         WHERE request_id = ?1 AND app_type = 'codex' AND requested_service_tier IS NULL
               AND cost_multiplier = ?5 AND total_cost_usd = ?6",
        )?
        .execute(params![
            request_id,
            tier,
            new_multiplier,
            new_total,
            multiplier,
            total
        ])?;
    if changed > 0 {
        crate::usage_events::notify_log_recorded();
    }
    Ok(changed > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_fast_doubles_the_original_multiplier() {
        let base = Decimal::new(125, 2);
        for tier in ["fast", "priority"] {
            assert_eq!(normalize_requested_tier(tier), Some("fast"));
            assert_eq!(
                effective_cost_multiplier(base, Some(tier)),
                Decimal::new(25, 1)
            );
        }
        for tier in [
            None,
            Some("default"),
            Some("auto"),
            Some("ultrafast"),
            Some("unknown"),
        ] {
            assert_eq!(effective_cost_multiplier(base, tier), base);
        }
        assert_eq!(normalize_requested_tier(""), None);
    }

    #[test]
    fn enriching_the_same_request_does_not_double_twice_or_change_other_sources(
    ) -> Result<(), AppError> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE proxy_request_logs (
            request_id TEXT PRIMARY KEY, app_type TEXT, requested_service_tier TEXT,
            cost_multiplier TEXT, total_cost_usd TEXT);
            INSERT INTO proxy_request_logs VALUES
                ('id','codex',NULL,'1.25','0.01234567'),
                ('ordinary','codex','default','1','2.3'),
                ('other-app','claude',NULL,'1','1.25');",
        )?;
        assert!(fill_missing_tier(&conn, "id", Some("priority"))?);
        for (id, tier) in [
            ("id", Some("fast")),
            ("id", None),
            ("id", Some("default")),
            ("ordinary", Some("fast")),
            ("other-app", Some("fast")),
        ] {
            assert!(!fill_missing_tier(&conn, id, tier)?);
        }
        let values: (String, String, String) = conn.query_row(
            "SELECT requested_service_tier, cost_multiplier, total_cost_usd FROM proxy_request_logs WHERE request_id='id'",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        assert_eq!(values.0, "fast");
        assert_eq!(Decimal::from_str(&values.1).unwrap(), Decimal::new(25, 1));
        assert_eq!(values.2, "0.02469134");
        Ok(())
    }
}
