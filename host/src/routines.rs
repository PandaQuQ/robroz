//! Routines view over schedules: list a group's schedules, pause/resume or edit
//! fields, view paginated run history, and trigger a manual run now.
//!
//! Pausing only stops `tick` from creating new runs; a run already queued or
//! live is left alone. Resuming picks the next slot after now, no backfill.

use crate::extract::{Json, Path as AxumPath, Query};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use robroz_contract::{
    host_text, PatchSchedule, RunScheduleNowResponse, Schedule, ScheduleEntry, ScheduleRun,
    ScheduleRunSource, ScheduleRunStatus, ScheduleRuns, Schedules, SCHEDULE_RUNS_DEFAULT_LIMIT,
    SCHEDULE_RUNS_MAX_LIMIT,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;

use crate::{
    db_error, error_response, failure, group_exists, lock_db, new_id, now_rfc3339, schedule,
    AppState,
};

const COLUMNS: &str =
    "id, group_id, assignee_bot_id, cron, prompt, next_run_at, last_task_id, paused_at";

pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schedule_runs (
            id TEXT PRIMARY KEY,
            schedule_id TEXT NOT NULL,
            task_id TEXT,
            source TEXT NOT NULL,
            status TEXT NOT NULL,
            started_at TEXT NOT NULL,
            finished_at TEXT,
            failure_code TEXT,
            skip_reason TEXT,
            trigger_id TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_schedule_runs_schedule_started
            ON schedule_runs (schedule_id, started_at DESC, id DESC);
        CREATE INDEX IF NOT EXISTS idx_schedule_runs_task
            ON schedule_runs (task_id);",
    )
}

fn source_to_str(source: ScheduleRunSource) -> &'static str {
    match source {
        ScheduleRunSource::Schedule => "schedule",
        ScheduleRunSource::Manual => "manual",
        ScheduleRunSource::Trigger => "trigger",
    }
}

fn source_from_str(s: &str) -> ScheduleRunSource {
    match s {
        "manual" => ScheduleRunSource::Manual,
        "trigger" => ScheduleRunSource::Trigger,
        _ => ScheduleRunSource::Schedule,
    }
}

fn status_to_str(status: ScheduleRunStatus) -> &'static str {
    match status {
        ScheduleRunStatus::Started => "started",
        ScheduleRunStatus::Succeeded => "succeeded",
        ScheduleRunStatus::Failed => "failed",
        ScheduleRunStatus::Skipped => "skipped",
    }
}

fn status_from_str(s: &str) -> ScheduleRunStatus {
    match s {
        "succeeded" => ScheduleRunStatus::Succeeded,
        "failed" => ScheduleRunStatus::Failed,
        "skipped" => ScheduleRunStatus::Skipped,
        _ => ScheduleRunStatus::Started,
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn record_run(
    conn: &Connection,
    schedule_id: &str,
    task_id: Option<&str>,
    source: ScheduleRunSource,
    status: ScheduleRunStatus,
    started_at: &str,
    finished_at: Option<&str>,
    failure_code: Option<&str>,
    skip_reason: Option<&str>,
    trigger_id: Option<&str>,
) -> rusqlite::Result<String> {
    let id = new_id();
    conn.execute(
        "INSERT INTO schedule_runs
            (id, schedule_id, task_id, source, status, started_at, finished_at,
             failure_code, skip_reason, trigger_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            id,
            schedule_id,
            task_id,
            source_to_str(source),
            status_to_str(status),
            started_at,
            finished_at,
            failure_code,
            skip_reason,
            trigger_id,
        ],
    )?;
    Ok(id)
}

pub(crate) fn finish_run_for_task(
    conn: &Connection,
    task_id: &str,
    status: ScheduleRunStatus,
    finished_at: &str,
    failure_code: Option<&str>,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE schedule_runs
         SET status = ?1, finished_at = ?2, failure_code = ?3
         WHERE task_id = ?4 AND status = 'started'",
        params![status_to_str(status), finished_at, failure_code, task_id],
    )?;
    Ok(())
}

pub(crate) fn failure_code_str(code: robroz_contract::FailureCode) -> Option<String> {
    serde_json::to_value(code)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
}

fn entry_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduleEntry> {
    let paused_at: Option<String> = row.get(7)?;
    Ok(ScheduleEntry {
        schedule: Schedule {
            id: row.get(0)?,
            group_id: row.get(1)?,
            assignee_bot_id: row.get(2)?,
            cron: row.get(3)?,
            prompt: row.get(4)?,
            next_run_at: row.get(5)?,
            last_task_id: row.get(6)?,
        },
        paused: paused_at.is_some(),
    })
}

fn load(conn: &Connection, id: &str) -> rusqlite::Result<Option<ScheduleEntry>> {
    conn.query_row(
        &format!("SELECT {COLUMNS} FROM schedules WHERE id = ?1"),
        [id],
        entry_from_row,
    )
    .optional()
}

pub(crate) fn list_for_group(
    conn: &Connection,
    group_id: &str,
) -> rusqlite::Result<Vec<ScheduleEntry>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM schedules WHERE group_id = ?1 ORDER BY created_at, id"
    ))?;
    let rows = stmt.query_map([group_id], entry_from_row)?;
    rows.collect()
}

pub(crate) async fn list_schedules(
    State(state): State<AppState>,
    AxumPath(group_id): AxumPath<String>,
) -> Response {
    let conn = lock_db(&state);
    let result = (|| {
        if !group_exists(&conn, &group_id)? {
            return Ok(None);
        }
        list_for_group(&conn, &group_id).map(Some)
    })();
    drop(conn);
    match result {
        Ok(None) => error_response(StatusCode::NOT_FOUND, host_text::GROUP_NOT_FOUND),
        Ok(Some(schedules)) => (StatusCode::OK, Json(Schedules { schedules })).into_response(),
        Err(err) => db_error(err),
    }
}

/// `PATCH /api/schedules/{id}`
///
/// Accepts `PatchSchedule` (`paused?`, `cron?`, `prompt?`, `assigneeBotId?`).
/// Legacy `{"paused": bool}` behaves identically to before.
pub(crate) async fn update_schedule(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<PatchSchedule>,
) -> Response {
    if body.paused.is_none()
        && body.cron.is_none()
        && body.prompt.is_none()
        && body.assignee_bot_id.is_none()
    {
        return error_response(StatusCode::BAD_REQUEST, host_text::NOTHING_TO_CHANGE);
    }

    let conn = lock_db(&state);
    let result: rusqlite::Result<Result<ScheduleEntry, (StatusCode, &'static str)>> = (|| {
        let Some(current) = load(&conn, &id)? else {
            return Ok(Err((StatusCode::NOT_FOUND, host_text::ROUTINE_NOT_FOUND)));
        };

        let new_prompt = match body.prompt.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Ok(Err((StatusCode::BAD_REQUEST, host_text::NEED_TEXT)));
                }
                trimmed.to_string()
            }
            None => current.schedule.prompt.clone(),
        };

        let new_assignee = match body.assignee_bot_id.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                let member: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM memberships WHERE group_id = ?1 AND bot_id = ?2",
                    params![current.schedule.group_id, trimmed],
                    |r| r.get(0),
                )?;
                if member == 0 {
                    return Ok(Err((StatusCode::BAD_REQUEST, host_text::BOT_NOT_IN_GROUP)));
                }
                trimmed.to_string()
            }
            None => current.schedule.assignee_bot_id.clone(),
        };

        let (new_cron, parsed_new_cron) = match body.cron.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                let Some(parsed) = schedule::parse_cron(trimmed) else {
                    return Ok(Err((StatusCode::BAD_REQUEST, host_text::BAD_CRON)));
                };
                (trimmed.to_string(), Some(parsed))
            }
            None => (current.schedule.cron.clone(), None),
        };

        let effective_paused = body.paused.unwrap_or(current.paused);
        let resuming = current.paused && body.paused == Some(false);
        let cron_changed_while_active = parsed_new_cron.is_some() && !effective_paused;

        let new_next_run_at = if resuming || cron_changed_while_active {
            let parsed = parsed_new_cron.or_else(|| schedule::parse_cron(&new_cron));
            parsed
                .and_then(|c| schedule::next_after(&c, Utc::now()))
                .map(schedule::stamp)
                .unwrap_or(current.schedule.next_run_at.clone())
        } else {
            current.schedule.next_run_at.clone()
        };

        let now = now_rfc3339();
        match body.paused {
            Some(true) => {
                conn.execute(
                    "UPDATE schedules
                     SET cron = ?1, prompt = ?2, assignee_bot_id = ?3,
                         paused_at = COALESCE(paused_at, ?4), next_run_at = ?5
                     WHERE id = ?6",
                    params![new_cron, new_prompt, new_assignee, now, new_next_run_at, id],
                )?;
            }
            Some(false) => {
                conn.execute(
                    "UPDATE schedules
                     SET cron = ?1, prompt = ?2, assignee_bot_id = ?3,
                         paused_at = NULL, next_run_at = ?4
                     WHERE id = ?5",
                    params![new_cron, new_prompt, new_assignee, new_next_run_at, id],
                )?;
            }
            None => {
                conn.execute(
                    "UPDATE schedules
                     SET cron = ?1, prompt = ?2, assignee_bot_id = ?3, next_run_at = ?4
                     WHERE id = ?5",
                    params![new_cron, new_prompt, new_assignee, new_next_run_at, id],
                )?;
            }
        }

        match load(&conn, &id)? {
            Some(entry) => Ok(Ok(entry)),
            None => Ok(Err((StatusCode::NOT_FOUND, host_text::ROUTINE_NOT_FOUND))),
        }
    })();
    drop(conn);

    match result {
        Ok(Ok(entry)) => (StatusCode::OK, Json(entry)).into_response(),
        Ok(Err((status, msg))) => error_response(status, msg),
        Err(err) => db_error(err),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct ListRunsQuery {
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    cursor: Option<String>,
}

/// `GET /api/schedules/{id}/runs?limit=50[&cursor=...]`
pub(crate) async fn list_runs(
    State(state): State<AppState>,
    AxumPath(schedule_id): AxumPath<String>,
    Query(query): Query<ListRunsQuery>,
) -> Response {
    let limit = query
        .limit
        .unwrap_or(SCHEDULE_RUNS_DEFAULT_LIMIT)
        .clamp(1, SCHEDULE_RUNS_MAX_LIMIT) as usize;

    let cursor_parts = query
        .cursor
        .as_deref()
        .and_then(|c| c.split_once('|'))
        .map(|(ts, id)| (ts.to_string(), id.to_string()));

    let conn = lock_db(&state);
    let result: rusqlite::Result<Option<ScheduleRuns>> = (|| {
        if load(&conn, &schedule_id)?.is_none() {
            return Ok(None);
        }

        let fetch_limit = (limit + 1) as i64;
        let mut runs = Vec::with_capacity(limit + 1);
        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<ScheduleRun> {
            let id: String = r.get(0)?;
            let sched_id: String = r.get(1)?;
            let live_task_id: Option<String> = r.get(2)?;
            let source = source_from_str(&r.get::<_, String>(3)?);
            let mut status = status_from_str(&r.get::<_, String>(4)?);
            let started_at: String = r.get(5)?;
            let mut finished_at: Option<String> = r.get(6)?;
            let mut failure_code: Option<String> = r.get(7)?;
            let skip_reason: Option<String> = r.get(8)?;
            let trigger_id: Option<String> = r.get(9)?;
            let task_state: Option<String> = r.get(10)?;
            let task_updated_at: Option<String> = r.get(11)?;
            let task_failure: Option<String> = r.get(12)?;
            let task_failure_data: Option<String> = r.get(13)?;

            // Live-sync if the linked task already finished through any path
            // (pump, watchdog, approval denial, router, etc.).
            if status == ScheduleRunStatus::Started && task_state.as_deref() == Some("done") {
                let (fc, _) = failure::codes(task_failure.as_deref(), task_failure_data.as_deref());
                if let Some(code) = fc {
                    status = ScheduleRunStatus::Failed;
                    failure_code = failure_code_str(code);
                } else {
                    status = ScheduleRunStatus::Succeeded;
                    failure_code = None;
                }
                if finished_at.is_none() {
                    finished_at = task_updated_at;
                }
            }

            Ok(ScheduleRun {
                id,
                schedule_id: sched_id,
                task_id: live_task_id,
                source,
                status,
                started_at,
                finished_at,
                failure_code: if status == ScheduleRunStatus::Failed {
                    failure_code
                } else {
                    None
                },
                skip_reason: if status == ScheduleRunStatus::Skipped {
                    skip_reason
                } else {
                    None
                },
                trigger_id: if source == ScheduleRunSource::Trigger {
                    trigger_id
                } else {
                    None
                },
            })
        };

        if let Some((cur_ts, cur_id)) = cursor_parts {
            let mut stmt = conn.prepare(
                "SELECT r.id, r.schedule_id, t.id, r.source, r.status, r.started_at,
                        r.finished_at, r.failure_code, r.skip_reason, r.trigger_id,
                        t.state, t.updated_at, t.failure, t.failure_data
                 FROM schedule_runs r
                 LEFT JOIN tasks t ON t.id = r.task_id
                 WHERE r.schedule_id = ?1
                   AND (r.started_at < ?2 OR (r.started_at = ?2 AND r.id < ?3))
                 ORDER BY r.started_at DESC, r.id DESC
                 LIMIT ?4",
            )?;
            let rows =
                stmt.query_map(params![schedule_id, cur_ts, cur_id, fetch_limit], map_row)?;
            for row in rows {
                runs.push(row?);
            }
        } else {
            let mut stmt = conn.prepare(
                "SELECT r.id, r.schedule_id, t.id, r.source, r.status, r.started_at,
                        r.finished_at, r.failure_code, r.skip_reason, r.trigger_id,
                        t.state, t.updated_at, t.failure, t.failure_data
                 FROM schedule_runs r
                 LEFT JOIN tasks t ON t.id = r.task_id
                 WHERE r.schedule_id = ?1
                 ORDER BY r.started_at DESC, r.id DESC
                 LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![schedule_id, fetch_limit], map_row)?;
            for row in rows {
                runs.push(row?);
            }
        }

        let next_cursor = if runs.len() > limit {
            runs.pop();
            runs.last().map(|r| format!("{}|{}", r.started_at, r.id))
        } else {
            None
        };

        Ok(Some(ScheduleRuns { runs, next_cursor }))
    })();
    drop(conn);

    match result {
        Ok(None) => error_response(StatusCode::NOT_FOUND, host_text::ROUTINE_NOT_FOUND),
        Ok(Some(page)) => (StatusCode::OK, Json(page)).into_response(),
        Err(err) => db_error(err),
    }
}

/// `POST /api/schedules/{id}/run`
///
/// Runs the routine once now, even if paused, without modifying `paused` or
/// `nextRunAt`. Returns `409 schedule_run_in_progress` if a previous run is
/// still queued or live.
pub(crate) async fn run_now(
    State(state): State<AppState>,
    AxumPath(schedule_id): AxumPath<String>,
) -> Response {
    let conn = lock_db(&state);
    let result: rusqlite::Result<Result<RunScheduleNowResponse, (StatusCode, &'static str)>> =
        (|| {
            let Some(entry) = load(&conn, &schedule_id)? else {
                return Ok(Err((StatusCode::NOT_FOUND, host_text::ROUTINE_NOT_FOUND)));
            };

            let tx = conn.unchecked_transaction()?;
            if crate::bros::is_deleted(&tx, &entry.schedule.assignee_bot_id)? {
                return Ok(Err((StatusCode::NOT_FOUND, host_text::BRO_NOT_FOUND)));
            }
            if crate::bros::is_paused(&tx, &entry.schedule.assignee_bot_id)? {
                let now = now_rfc3339();
                let run_id = record_run(
                    &tx,
                    &schedule_id,
                    None,
                    ScheduleRunSource::Manual,
                    ScheduleRunStatus::Skipped,
                    &now,
                    Some(&now),
                    None,
                    Some(robroz_contract::SCHEDULE_RUN_SKIP_BOT_PAUSED),
                    None,
                )?;
                tx.commit()?;
                let run = ScheduleRun {
                    id: run_id,
                    schedule_id,
                    task_id: None,
                    source: ScheduleRunSource::Manual,
                    status: ScheduleRunStatus::Skipped,
                    started_at: now.clone(),
                    finished_at: Some(now),
                    failure_code: None,
                    skip_reason: Some(robroz_contract::SCHEDULE_RUN_SKIP_BOT_PAUSED.to_string()),
                    trigger_id: None,
                };
                return Ok(Ok(RunScheduleNowResponse { run, task_id: None }));
            }
            let prev_active = match &entry.schedule.last_task_id {
                Some(task_id) => schedule::last_task_is_live(&tx, task_id)?,
                None => false,
            };
            if prev_active {
                return Ok(Err((
                    StatusCode::CONFLICT,
                    host_text::SCHEDULE_RUN_IN_PROGRESS,
                )));
            }

            let task_id = new_id();
            let now = now_rfc3339();
            tx.execute(
                "INSERT INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at,
                                    container_up, get_count, briefing, schedule_id)
                 VALUES (?1, ?2, ?3, ?4, 'queued', ?5, ?5, 0, 0, 1, ?6)",
                params![
                    task_id,
                    entry.schedule.group_id,
                    entry.schedule.assignee_bot_id,
                    entry.schedule.prompt,
                    now,
                    schedule_id,
                ],
            )?;
            // Update last_task_id only; paused_at and next_run_at are untouched.
            tx.execute(
                "UPDATE schedules SET last_task_id = ?1 WHERE id = ?2",
                params![task_id, schedule_id],
            )?;
            let run_id = record_run(
                &tx,
                &schedule_id,
                Some(&task_id),
                ScheduleRunSource::Manual,
                ScheduleRunStatus::Started,
                &now,
                None,
                None,
                None,
                None,
            )?;
            tx.commit()?;

            let run = ScheduleRun {
                id: run_id,
                schedule_id,
                task_id: Some(task_id.clone()),
                source: ScheduleRunSource::Manual,
                status: ScheduleRunStatus::Started,
                started_at: now,
                finished_at: None,
                failure_code: None,
                skip_reason: None,
                trigger_id: None,
            };
            Ok(Ok(RunScheduleNowResponse {
                run,
                task_id: Some(task_id),
            }))
        })();
    drop(conn);

    match result {
        Ok(Ok(resp)) => (StatusCode::ACCEPTED, Json(resp)).into_response(),
        Ok(Err((status, msg))) => error_response(status, msg),
        Err(err) => db_error(err),
    }
}
