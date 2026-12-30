//! Wave 5 P4-3: Per-bot runtime isolation (`contract-v0.4.8`).
//!
//! - `GET /api/bros/{id}/runtime`
//! - `PATCH /api/bros/{id}/runtime`
//!
//! Changes apply only to tasks created/started after the change; tasks already
//! queued or running keep the runtime snapshotted in `task_runtimes`.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use robroz_contract::v0413::BroRuntimeSettings;
use robroz_contract::{host_text, BroRuntime, PatchBroRuntime, RuntimeIsolation};
use rusqlite::{params, Connection, OptionalExtension};

use crate::extract::{Json, Path as AxumPath};
use crate::users::CurrentUser;
use crate::{bros, db_error, error_response, lock_db, now_rfc3339, users, AppState};

pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS bro_runtimes (
            bot_id TEXT PRIMARY KEY,
            isolation TEXT NOT NULL DEFAULT 'group_shared',
            updated_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS task_runtimes (
            task_id TEXT PRIMARY KEY,
            isolation TEXT NOT NULL
        );
        CREATE TRIGGER IF NOT EXISTS trg_tasks_snapshot_runtime_isolation
        AFTER INSERT ON tasks
        BEGIN
            INSERT OR IGNORE INTO task_runtimes (task_id, isolation)
            VALUES (
                NEW.id,
                COALESCE(
                    (SELECT isolation FROM bro_runtimes WHERE bot_id = NEW.assignee_bot_id),
                    'group_shared'
                )
            );
        END;",
    )
}

pub(crate) fn isolation_to_str(isolation: RuntimeIsolation) -> &'static str {
    match isolation {
        RuntimeIsolation::GroupShared => "group_shared",
        RuntimeIsolation::PerBot => "per_bot",
    }
}

pub(crate) fn isolation_from_str(s: &str) -> RuntimeIsolation {
    match s {
        "per_bot" => RuntimeIsolation::PerBot,
        _ => RuntimeIsolation::GroupShared,
    }
}

fn bot_exists(conn: &Connection, bot_id: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM bots WHERE id = ?1 AND deleted_at IS NULL)",
        [bot_id],
        |r| r.get(0),
    )
}

pub(crate) fn isolation_for_bot(
    conn: &Connection,
    bot_id: &str,
) -> rusqlite::Result<RuntimeIsolation> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT isolation FROM bro_runtimes WHERE bot_id = ?1",
            [bot_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw.as_deref().map(isolation_from_str).unwrap_or_default())
}

/// `GET /api/bros/{id}/runtime`
pub(crate) async fn get_runtime(
    State(state): State<AppState>,
    AxumPath(bot_id): AxumPath<String>,
) -> Response {
    let conn = lock_db(&state);
    match bot_exists(&conn, &bot_id) {
        Ok(true) => {}
        Ok(false) => return error_response(StatusCode::NOT_FOUND, host_text::BRO_NOT_FOUND),
        Err(err) => return db_error(err),
    }
    match (
        isolation_for_bot(&conn, &bot_id),
        crate::delegations::accepts_delegations_from_others(&conn, &bot_id),
    ) {
        (Ok(isolation), Ok(accept)) => (
            StatusCode::OK,
            Json(BroRuntimeSettings {
                runtime: BroRuntime { bot_id, isolation },
                accept_delegations_from_others: Some(accept),
            }),
        )
            .into_response(),
        (Err(err), _) | (_, Err(err)) => db_error(err),
    }
}

/// `PATCH /api/bros/{id}/runtime`
pub(crate) async fn patch_runtime(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(bot_id): AxumPath<String>,
    Json(body): Json<PatchBroRuntime>,
) -> Response {
    let conn = lock_db(&state);
    match bot_exists(&conn, &bot_id) {
        Ok(true) => {}
        Ok(false) => return error_response(StatusCode::NOT_FOUND, host_text::BRO_NOT_FOUND),
        Err(err) => return db_error(err),
    }
    match bros::owned_by(&conn, &bot_id, &user) {
        Ok(Some(true)) => {}
        Ok(Some(false) | None) => {
            return match users::owner_of(&conn, &bot_id) {
                Ok(owner) => bros::not_owner(owner),
                Err(err) => db_error(err),
            };
        }
        Err(err) => return db_error(err),
    }

    let now = now_rfc3339();
    if let Err(err) = conn.execute(
        "INSERT INTO bro_runtimes (bot_id, isolation, updated_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(bot_id) DO UPDATE SET
             isolation = excluded.isolation,
             updated_at = excluded.updated_at",
        params![bot_id, isolation_to_str(body.isolation), now],
    ) {
        return db_error(err);
    }

    (
        StatusCode::OK,
        Json(BroRuntime {
            bot_id,
            isolation: body.isolation,
        }),
    )
        .into_response()
}
