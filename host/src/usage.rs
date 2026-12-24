//! Per-user token usage statistics and CSV export (#230).
//!
//! - `GET /api/usage` returns a [`UsageReport`] scoped strictly to the
//!   authenticated caller (`CurrentUser`). Even an admin sees only their own
//!   usage; there is no `userId` parameter and no `user` value for `groupBy`.
//! - `GET /api/usage/csv` returns the same report rendered via
//!   [`UsageReport::to_csv`] as `text/csv; charset=utf-8` with a
//!   `Content-Disposition` attachment filename.

use std::collections::{BTreeMap, HashMap};

use axum::extract::{Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use robroz_contract::{
    error_codes, CodedError, UsageBucket, UsageGroupBy, UsageReport, UsageRow, UsageTotals,
};
use rusqlite::{params, Connection};

use crate::users::CurrentUser;
use crate::{db_error, lock_db, new_id, now_rfc3339, AppState};

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS token_usage (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL,
    bot_id TEXT NOT NULL,
    bot_name TEXT NOT NULL,
    model TEXT NOT NULL,
    input_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    total_tokens INTEGER NOT NULL,
    estimated INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_token_usage_user_created
    ON token_usage (user_id, created_at);
";

/// A single recorded model call.
pub struct RecordUsage<'a> {
    pub user_id: &'a str,
    pub bot_id: &'a str,
    pub bot_name: &'a str,
    pub model: &'a str,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub estimated: bool,
    pub created_at: Option<&'a str>,
}

/// Persist one token-usage row. Safe to call after any model turn.
pub fn record(conn: &Connection, entry: &RecordUsage<'_>) -> rusqlite::Result<()> {
    let total = entry.input_tokens.saturating_add(entry.output_tokens);
    let ts = entry
        .created_at
        .map(str::to_string)
        .unwrap_or_else(now_rfc3339);
    conn.execute(
        "INSERT INTO token_usage (
             id, user_id, bot_id, bot_name, model,
             input_tokens, output_tokens, total_tokens, estimated, created_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            new_id(),
            entry.user_id,
            entry.bot_id,
            entry.bot_name,
            entry.model,
            entry.input_tokens as i64,
            entry.output_tokens as i64,
            total as i64,
            i64::from(entry.estimated),
            ts,
        ],
    )?;
    Ok(())
}

/// Deterministic token estimate used when a provider returns no usage counts.
pub(crate) fn estimate_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    let mut ascii_bytes: u64 = 0;
    let mut non_ascii_chars: u64 = 0;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_bytes += 1;
        } else {
            non_ascii_chars += 1;
        }
    }
    (ascii_bytes.div_ceil(4) + non_ascii_chars).max(1)
}

/// Record estimated usage for a completed task run on `bot_id`, resolving the
/// bro's owner (`COALESCE(owner_user_id, 'local-admin')`) and current name.
pub(crate) fn record_for_bot(
    conn: &Connection,
    bot_id: &str,
    model: &str,
    input_tokens: u64,
    output_tokens: u64,
    estimated: bool,
) -> rusqlite::Result<()> {
    let (user_id, bot_name): (String, String) = conn
        .query_row(
            "SELECT COALESCE(owner_user_id, 'local-admin'), name FROM bots WHERE id = ?1",
            [bot_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap_or_else(|_| ("local-admin".to_string(), bot_id.to_string()));
    record(
        conn,
        &RecordUsage {
            user_id: &user_id,
            bot_id,
            bot_name: &bot_name,
            model,
            input_tokens,
            output_tokens,
            estimated,
            created_at: None,
        },
    )
}

struct ParsedQuery {
    from: NaiveDate,
    to: NaiveDate,
    bucket: UsageBucket,
    group_by: Vec<UsageGroupBy>,
    bot_id: Option<String>,
    model: Option<String>,
}

fn bad_request(message: &str, code: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(CodedError {
            error: message.to_string(),
            code: code.to_string(),
        }),
    )
        .into_response()
}

fn parse_query(
    params: &HashMap<String, String>,
) -> Result<ParsedQuery, (&'static str, &'static str)> {
    let from_raw = params.get("from").map(String::as_str).unwrap_or("");
    let to_raw = params.get("to").map(String::as_str).unwrap_or("");
    let from = NaiveDate::parse_from_str(from_raw, "%Y-%m-%d").map_err(|_| {
        (
            "from 必须是 YYYY-MM-DD 日期",
            error_codes::v03::BAD_USAGE_RANGE,
        )
    })?;
    let to = NaiveDate::parse_from_str(to_raw, "%Y-%m-%d").map_err(|_| {
        (
            "to 必须是 YYYY-MM-DD 日期",
            error_codes::v03::BAD_USAGE_RANGE,
        )
    })?;
    if from > to {
        return Err(("from 不能晚于 to", error_codes::v03::BAD_USAGE_RANGE));
    }
    let span = (to - from).num_days();
    if span > i64::from(robroz_contract::v03::USAGE_RANGE_MAX_DAYS) {
        return Err(("查询区间不能超过 366 天", error_codes::v03::BAD_USAGE_RANGE));
    }

    let bucket = match params.get("bucket").map(|s| s.trim()) {
        None | Some("") | Some("day") => UsageBucket::Day,
        Some("week") => UsageBucket::Week,
        Some("month") => UsageBucket::Month,
        Some(_) => {
            return Err((
                "bucket 只能是 day、week 或 month",
                error_codes::v03::BAD_USAGE_RANGE,
            ));
        }
    };

    let group_by = match params.get("groupBy") {
        None => Vec::new(),
        Some(raw) => UsageGroupBy::parse_list(raw).ok_or((
            "groupBy 只能是 bro、model 或 bro,model",
            error_codes::v03::BAD_USAGE_GROUP_BY,
        ))?,
    };

    let bot_id = params
        .get("botId")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let model = params
        .get("model")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    Ok(ParsedQuery {
        from,
        to,
        bucket,
        group_by,
        bot_id,
        model,
    })
}

fn bucket_start(date: NaiveDate, bucket: UsageBucket) -> NaiveDate {
    match bucket {
        UsageBucket::Day => date,
        UsageBucket::Week => {
            let offset = i64::from(date.weekday().num_days_from_monday());
            date - Duration::days(offset)
        }
        UsageBucket::Month => NaiveDate::from_ymd_opt(date.year(), date.month(), 1).unwrap_or(date),
    }
}

fn parse_utc_date(created_at: &str) -> Option<NaiveDate> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(created_at) {
        return Some(dt.with_timezone(&Utc).date_naive());
    }
    created_at
        .get(0..10)
        .and_then(|s| NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
}

#[derive(Default)]
struct Agg {
    bot_name: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
    total_tokens: u64,
    calls: u64,
    estimated: bool,
}

fn query_report(
    conn: &Connection,
    user_id: &str,
    q: &ParsedQuery,
) -> rusqlite::Result<UsageReport> {
    // Load live bot names so renamed bros reflect their latest name while
    // deleted bros fall back to the name stored on the usage row.
    let mut live_names: HashMap<String, String> = HashMap::new();
    {
        let mut stmt = conn.prepare("SELECT id, name FROM bots")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (id, name) = row?;
            live_names.insert(id, name);
        }
    }

    let mut stmt = conn.prepare(
        "SELECT bot_id, bot_name, model, input_tokens, output_tokens, total_tokens, estimated, created_at
         FROM token_usage
         WHERE user_id = ?1
           AND (?2 IS NULL OR bot_id = ?2)
           AND (?3 IS NULL OR model = ?3)",
    )?;
    let rows = stmt.query_map(
        params![user_id, q.bot_id.as_deref(), q.model.as_deref()],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?.max(0) as u64,
                r.get::<_, i64>(4)?.max(0) as u64,
                r.get::<_, i64>(5)?.max(0) as u64,
                r.get::<_, i64>(6)? != 0,
                r.get::<_, String>(7)?,
            ))
        },
    )?;

    let by_bro = q.group_by.contains(&UsageGroupBy::Bro);
    let by_model = q.group_by.contains(&UsageGroupBy::Model);

    // Key: (period_start, dim1, dim2) in requested group_by order so BTreeMap
    // naturally yields rows ordered by periodStart, then group_by dimensions.
    type BucketKey = (String, String, String);
    type BucketVal = (Option<String>, Option<String>, Agg);
    let mut grouped: BTreeMap<BucketKey, BucketVal> = BTreeMap::new();

    for row in rows {
        let (bot_id, stored_name, model, input, output, total, estimated, created_at) = row?;
        let Some(date) = parse_utc_date(&created_at) else {
            continue;
        };
        if date < q.from || date > q.to {
            continue;
        }
        let period = bucket_start(date, q.bucket).format("%Y-%m-%d").to_string();
        let opt_bot_id = by_bro.then_some(bot_id.clone());
        let opt_model = by_model.then_some(model.clone());

        let (k1, k2) = match q.group_by.as_slice() {
            [] => (String::new(), String::new()),
            [UsageGroupBy::Bro] => (bot_id.clone(), String::new()),
            [UsageGroupBy::Model] => (model.clone(), String::new()),
            [UsageGroupBy::Bro, UsageGroupBy::Model] => (bot_id.clone(), model.clone()),
            [UsageGroupBy::Model, UsageGroupBy::Bro] => (model.clone(), bot_id.clone()),
            _ => (bot_id.clone(), model.clone()),
        };

        let entry = grouped
            .entry((period, k1, k2))
            .or_insert_with(|| (opt_bot_id, opt_model, Agg::default()));
        if by_bro {
            let resolved_name = live_names.get(&bot_id).cloned().unwrap_or(stored_name);
            entry.2.bot_name = Some(resolved_name);
        }
        entry.2.input_tokens = entry.2.input_tokens.saturating_add(input);
        entry.2.output_tokens = entry.2.output_tokens.saturating_add(output);
        entry.2.total_tokens = entry.2.total_tokens.saturating_add(total);
        entry.2.calls = entry.2.calls.saturating_add(1);
        entry.2.estimated |= estimated;
    }

    let mut report_rows = Vec::with_capacity(grouped.len());
    let mut totals = UsageTotals::default();

    for ((period_start, _, _), (bot_id, model, agg)) in grouped {
        totals.input_tokens = totals.input_tokens.saturating_add(agg.input_tokens);
        totals.output_tokens = totals.output_tokens.saturating_add(agg.output_tokens);
        totals.total_tokens = totals.total_tokens.saturating_add(agg.total_tokens);
        totals.calls = totals.calls.saturating_add(agg.calls);

        report_rows.push(UsageRow {
            period_start,
            bot_id,
            bot_name: if by_bro { agg.bot_name } else { None },
            model,
            input_tokens: agg.input_tokens,
            output_tokens: agg.output_tokens,
            total_tokens: agg.total_tokens,
            calls: agg.calls,
            estimated: agg.estimated,
        });
    }

    Ok(UsageReport {
        from: q.from.format("%Y-%m-%d").to_string(),
        to: q.to.format("%Y-%m-%d").to_string(),
        bucket: q.bucket,
        group_by: q.group_by.clone(),
        rows: report_rows,
        totals,
    })
}

/// `GET /api/usage`
pub(crate) async fn get_usage(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let q = match parse_query(&params) {
        Ok(q) => q,
        Err((msg, code)) => return bad_request(msg, code),
    };
    let conn = lock_db(&state);
    match query_report(&conn, &user.0, &q) {
        Ok(report) => Json(report).into_response(),
        Err(err) => db_error(err),
    }
}

/// `GET /api/usage/csv`
pub(crate) async fn get_usage_csv(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let q = match parse_query(&params) {
        Ok(q) => q,
        Err((msg, code)) => return bad_request(msg, code),
    };
    let conn = lock_db(&state);
    let report = match query_report(&conn, &user.0, &q) {
        Ok(r) => r,
        Err(err) => return db_error(err),
    };
    let csv = report.to_csv();
    let filename = format!("robroz-usage-{}-{}.csv", report.from, report.to);
    let disposition = format!("attachment; filename=\"{filename}\"");
    let mut resp = (StatusCode::OK, csv).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    if let Ok(val) = HeaderValue::from_str(&disposition) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, val);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_start_monday_and_month() {
        // 2026-12-24 is a Thursday; Monday of that week is 2026-12-21.
        let thu = NaiveDate::from_ymd_opt(2026, 12, 24).unwrap();
        assert_eq!(
            bucket_start(thu, UsageBucket::Day),
            NaiveDate::from_ymd_opt(2026, 12, 24).unwrap()
        );
        assert_eq!(
            bucket_start(thu, UsageBucket::Week),
            NaiveDate::from_ymd_opt(2026, 12, 21).unwrap()
        );
        assert_eq!(
            bucket_start(thu, UsageBucket::Month),
            NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()
        );
    }
}
