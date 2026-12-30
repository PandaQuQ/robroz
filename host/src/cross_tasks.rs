//! P0-3: Cross-session task list (`GET /api/tasks`) and deep links.
//!
//! Returns tasks across every group and DM the authenticated caller can access,
//! ordered newest `updatedAt` first with stable `(updated_at, id)` cursor
//! pagination.

use std::collections::{HashMap, HashSet};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use robroz_contract::{
    task_deep_link, CrossSessionTask, CrossSessionTasks, TaskState,
    CROSS_SESSION_TASKS_DEFAULT_LIMIT, CROSS_SESSION_TASKS_MAX_LIMIT,
};
use rusqlite::ToSql;

use crate::extract::{Json, Query};
use crate::users::CurrentUser;
use crate::{db_error, error_response, lock_db, AppState, TENANT_ID};

type ListQuery = HashMap<String, String>;

fn parse_state(raw: &str) -> Option<TaskState> {
    match raw {
        "queued" => Some(TaskState::Queued),
        "running" => Some(TaskState::Running),
        "blocked" => Some(TaskState::Blocked),
        "done" => Some(TaskState::Done),
        _ => None,
    }
}

fn state_str(state: TaskState) -> &'static str {
    match state {
        TaskState::Queued => "queued",
        TaskState::Running => "running",
        TaskState::Blocked => "blocked",
        TaskState::Done => "done",
    }
}

fn parse_cursor(raw: &str) -> Option<(&str, &str)> {
    let (ts, id) = raw.split_once('|')?;
    if ts.is_empty() || id.is_empty() {
        return None;
    }
    Some((ts, id))
}

fn format_cursor(updated_at: &str, id: &str) -> String {
    format!("{updated_at}|{id}")
}

pub(crate) async fn list_tasks(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Query(query): Query<ListQuery>,
) -> Response {
    let param = |key: &str| query.get(key).map(String::as_str).filter(|v| !v.is_empty());

    let statuses: Vec<TaskState> = match param("status") {
        None => vec![TaskState::Queued, TaskState::Running, TaskState::Blocked],
        Some(raw) => {
            let mut out = Vec::new();
            for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let Some(st) = parse_state(part) else {
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        robroz_contract::host_text::BAD_STATUS,
                    );
                };
                if !out.contains(&st) {
                    out.push(st);
                }
            }
            if out.is_empty() {
                vec![TaskState::Queued, TaskState::Running, TaskState::Blocked]
            } else {
                out
            }
        }
    };

    let limit: usize = match param("limit") {
        None => CROSS_SESSION_TASKS_DEFAULT_LIMIT,
        Some(raw) => match raw.parse::<usize>() {
            Ok(0) | Err(_) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    robroz_contract::host_text::BAD_REQUEST_FORMAT,
                );
            }
            Ok(n) => n.min(CROSS_SESSION_TASKS_MAX_LIMIT),
        },
    };

    let cursor = match param("cursor") {
        None => None,
        Some(raw) => match parse_cursor(raw) {
            Some((ts, id)) => Some((ts.to_string(), id.to_string())),
            None => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    robroz_contract::host_text::BAD_REQUEST_FORMAT,
                );
            }
        },
    };

    let conn = lock_db(&state);
    let result = (|| -> rusqlite::Result<CrossSessionTasks> {
        let mut values: Vec<String> = vec![TENANT_ID.to_string()];
        let mut placeholders = Vec::with_capacity(statuses.len());
        for st in &statuses {
            values.push(state_str(*st).to_string());
            placeholders.push(format!("?{}", values.len()));
        }
        let mut where_parts = vec![
            "g.tenant_id = ?1".to_string(),
            format!("t.state IN ({})", placeholders.join(", ")),
        ];
        if let Some((ref cur_ts, ref cur_id)) = cursor {
            values.push(cur_ts.clone());
            let ts_idx = values.len();
            values.push(cur_id.clone());
            let id_idx = values.len();
            where_parts.push(format!(
                "(t.updated_at < ?{ts_idx} OR (t.updated_at = ?{ts_idx} AND t.id < ?{id_idx}))"
            ));
        }
        let sql = format!(
            "SELECT t.id, t.group_id, g.name, g.dm_bot_id IS NOT NULL,
                    t.assignee_bot_id, b.name, t.state, t.prompt, t.created_at, t.updated_at,
                    t.canceled_reason
             FROM tasks t
             JOIN groups g ON g.id = t.group_id
             JOIN bots b ON b.id = t.assignee_bot_id
             WHERE {}
             ORDER BY t.updated_at DESC, t.id DESC",
            where_parts.join(" AND ")
        );
        let mut stmt = conn.prepare(&sql)?;
        let args: Vec<&dyn ToSql> = values.iter().map(|v| v as &dyn ToSql).collect();
        let mut rows = stmt.query(args.as_slice())?;

        let mut group_access: HashMap<String, bool> = HashMap::new();
        let mut tasks = Vec::with_capacity(limit);
        let mut has_more = false;
        let mut seen_ids: HashSet<String> = HashSet::new();

        while let Some(row) = rows.next()? {
            let group_id: String = row.get(1)?;
            let allowed = if let Some(&cached) = group_access.get(&group_id) {
                cached
            } else {
                let ok = crate::groups::user_can_see_group(&conn, &group_id, &user)? == Some(true);
                group_access.insert(group_id.clone(), ok);
                ok
            };
            if !allowed {
                continue;
            }
            if tasks.len() == limit {
                has_more = true;
                break;
            }
            let id: String = row.get(0)?;
            if !seen_ids.insert(id.clone()) {
                continue;
            }
            let state_raw: String = row.get(6)?;
            let Some(task_state) = parse_state(&state_raw) else {
                continue;
            };
            let deep_link = task_deep_link(&id);
            tasks.push(CrossSessionTask {
                id,
                group_id,
                group_name: row.get(2)?,
                is_dm: row.get(3)?,
                assignee_bot_id: row.get(4)?,
                assignee_bot_name: row.get(5)?,
                state: task_state,
                prompt: row.get(7)?,
                created_at: row.get(8)?,
                updated_at: row.get(9)?,
                deep_link,
                canceled_reason: row.get(10)?,
            });
        }
        let next_cursor = if has_more {
            tasks
                .last()
                .map(|last| format_cursor(&last.updated_at, &last.id))
        } else {
            None
        };
        Ok(CrossSessionTasks { tasks, next_cursor })
    })();
    drop(conn);
    match result {
        Ok(body) => (StatusCode::OK, Json(body)).into_response(),
        Err(err) => db_error(err),
    }
}
