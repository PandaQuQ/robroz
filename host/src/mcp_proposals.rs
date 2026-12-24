//! Wave 3 P2-1: In-chat custom MCP proposal cards (`contract-v0.4.6`).
//!
//! Security invariants:
//! - Only the requesting bro's owner may accept or dismiss (`403 not_bro_owner`).
//! - Accepting reuses `mcp::create_server_from_proposal` (exact same `#235` secret
//!   validation and stdio command approval rules as `POST /api/mcp/servers`).
//! - Stdio commands are only marked approved when `approveStdioCommand: true` is
//!   explicitly sent by the owner.
//! - Each proposal is single-use (`409 mcp_proposal_already_answered`).

use std::collections::HashSet;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use robroz_contract::{
    host_text, AcceptMcpProposalBody, AcceptMcpProposalResponse, CreateMcpProposal,
    CreateMcpServer, McpProposalCard, McpProposalSecretSpec, McpProposalStatus, McpProposals,
    MCP_PROPOSAL_SUMMARY_MAX,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;

use crate::extract::{Json, Path as AxumPath};
use crate::users::CurrentUser;
use crate::{
    bros, db_error, error_response, groups, lock_db, mcp, new_id, now_rfc3339, users, AppState,
};

pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS mcp_proposals (
            id TEXT PRIMARY KEY,
            group_id TEXT NOT NULL,
            bot_id TEXT NOT NULL,
            name TEXT NOT NULL,
            transport TEXT NOT NULL,
            command TEXT,
            args_json TEXT,
            url TEXT,
            secret_specs_json TEXT NOT NULL,
            summary TEXT,
            status TEXT NOT NULL,
            server_id TEXT,
            created_at TEXT NOT NULL,
            answered_at TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_mcp_proposals_group_status
            ON mcp_proposals (group_id, status);",
    )
}

#[derive(Debug, Deserialize)]
pub(crate) struct ListQuery {
    #[serde(default)]
    status: Option<String>,
}

fn status_to_str(status: McpProposalStatus) -> &'static str {
    match status {
        McpProposalStatus::Pending => "pending",
        McpProposalStatus::Installed => "installed",
        McpProposalStatus::Dismissed => "dismissed",
        McpProposalStatus::Expired => "expired",
    }
}

fn status_from_str(s: &str) -> McpProposalStatus {
    match s {
        "installed" => McpProposalStatus::Installed,
        "dismissed" => McpProposalStatus::Dismissed,
        "expired" => McpProposalStatus::Expired,
        _ => McpProposalStatus::Pending,
    }
}

fn load_bot_name(conn: &Connection, bot_id: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT name FROM bots WHERE id = ?1", [bot_id], |r| {
        r.get(0)
    })
    .optional()
}

#[allow(clippy::too_many_arguments)]
fn build_card(
    conn: &Connection,
    id: String,
    group_id: String,
    bot_id: String,
    name: String,
    transport: String,
    command: Option<String>,
    args_json: Option<String>,
    url: Option<String>,
    secret_specs_json: &str,
    summary: Option<String>,
    status_str: &str,
    server_id: Option<String>,
    created_at: String,
    answered_at: Option<String>,
) -> rusqlite::Result<McpProposalCard> {
    let bot_name = load_bot_name(conn, &bot_id)?.unwrap_or_else(|| bot_id.clone());
    let (owner_user_id, owner_name) = users::owner_of(conn, &bot_id)?;
    let args: Option<Vec<String>> = args_json
        .as_deref()
        .and_then(|j| serde_json::from_str(j).ok());
    let secret_specs: Vec<McpProposalSecretSpec> =
        serde_json::from_str(secret_specs_json).unwrap_or_default();
    Ok(McpProposalCard {
        id,
        group_id,
        bot_id,
        bot_name,
        name,
        transport,
        command,
        args,
        url,
        secret_specs,
        summary,
        status: status_from_str(status_str),
        server_id,
        owner_user_id,
        owner_name,
        created_at,
        answered_at,
    })
}

fn load_card_by_id(conn: &Connection, id: &str) -> rusqlite::Result<Option<McpProposalCard>> {
    let raw = conn
        .query_row(
            "SELECT id, group_id, bot_id, name, transport, command, args_json, url,
                    secret_specs_json, summary, status, server_id, created_at, answered_at
             FROM mcp_proposals WHERE id = ?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, String>(10)?,
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, String>(12)?,
                    r.get::<_, Option<String>>(13)?,
                ))
            },
        )
        .optional()?;
    match raw {
        Some((
            id,
            group_id,
            bot_id,
            name,
            transport,
            command,
            args_json,
            url,
            secret_specs_json,
            summary,
            status_str,
            server_id,
            created_at,
            answered_at,
        )) => Ok(Some(build_card(
            conn,
            id,
            group_id,
            bot_id,
            name,
            transport,
            command,
            args_json,
            url,
            &secret_specs_json,
            summary,
            &status_str,
            server_id,
            created_at,
            answered_at,
        )?)),
        None => Ok(None),
    }
}

/// `POST /api/groups/{id}/mcp-proposals`
pub(crate) async fn create(
    State(state): State<AppState>,
    AxumPath(group_id): AxumPath<String>,
    Extension(user): Extension<CurrentUser>,
    Json(body): Json<CreateMcpProposal>,
) -> Response {
    let name = body.name.trim().to_string();
    if name.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, host_text::NEED_NAME);
    }
    let transport = body.transport.trim().to_ascii_lowercase();
    if transport != "http" && transport != "stdio" {
        return error_response(StatusCode::BAD_REQUEST, "transport must be http or stdio");
    }
    if transport == "http" && body.url.as_deref().map(str::trim).unwrap_or("").is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "url is required for http transport",
        );
    }
    if transport == "stdio"
        && body
            .command
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
    {
        return error_response(StatusCode::BAD_REQUEST, host_text::NEED_COMMAND);
    }
    let summary = body
        .summary
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if summary
        .as_ref()
        .is_some_and(|s| s.chars().count() > MCP_PROPOSAL_SUMMARY_MAX)
    {
        return error_response(StatusCode::BAD_REQUEST, "summary is too long");
    }

    let conn = lock_db(&state);
    match groups::user_can_see_group(&conn, &group_id, &user) {
        Ok(None) => return error_response(StatusCode::NOT_FOUND, host_text::GROUP_NOT_FOUND),
        Ok(Some(false)) => {
            return error_response(StatusCode::FORBIDDEN, host_text::NOT_GROUP_MEMBER)
        }
        Ok(Some(true)) => {}
        Err(err) => return db_error(err),
    }
    let bot_id = body.bot_id.trim().to_string();
    match load_bot_name(&conn, &bot_id) {
        Ok(Some(_)) => {}
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "bot not found"),
        Err(err) => return db_error(err),
    }

    let id = new_id();
    let now = now_rfc3339();
    let args_json = body
        .args
        .as_ref()
        .and_then(|a| serde_json::to_string(a).ok());
    let secret_specs = body.secret_specs.unwrap_or_default();
    let secret_specs_json =
        serde_json::to_string(&secret_specs).unwrap_or_else(|_| "[]".to_string());

    let res = conn.execute(
        "INSERT INTO mcp_proposals
            (id, group_id, bot_id, name, transport, command, args_json, url,
             secret_specs_json, summary, status, server_id, created_at, answered_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, NULL, ?12, NULL)",
        params![
            id,
            group_id,
            bot_id,
            name,
            transport,
            body.command,
            args_json,
            body.url,
            secret_specs_json,
            summary,
            status_to_str(McpProposalStatus::Pending),
            now,
        ],
    );
    if let Err(err) = res {
        return db_error(err);
    }

    match load_card_by_id(&conn, &id) {
        Ok(Some(card)) => (StatusCode::CREATED, Json(card)).into_response(),
        Ok(None) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "mcp proposal lost"),
        Err(err) => db_error(err),
    }
}

/// `GET /api/groups/{id}/mcp-proposals?status=pending|all`
pub(crate) async fn list(
    State(state): State<AppState>,
    AxumPath(group_id): AxumPath<String>,
    Extension(user): Extension<CurrentUser>,
    Query(query): Query<ListQuery>,
) -> Response {
    let show_all = query
        .status
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("all"));
    let conn = lock_db(&state);
    match groups::user_can_see_group(&conn, &group_id, &user) {
        Ok(None) => return error_response(StatusCode::NOT_FOUND, host_text::GROUP_NOT_FOUND),
        Ok(Some(false)) => {
            return error_response(StatusCode::FORBIDDEN, host_text::NOT_GROUP_MEMBER)
        }
        Ok(Some(true)) => {}
        Err(err) => return db_error(err),
    }

    let sql = if show_all {
        "SELECT id, group_id, bot_id, name, transport, command, args_json, url,
                secret_specs_json, summary, status, server_id, created_at, answered_at
         FROM mcp_proposals
         WHERE group_id = ?1
         ORDER BY created_at DESC, id DESC"
    } else {
        "SELECT id, group_id, bot_id, name, transport, command, args_json, url,
                secret_specs_json, summary, status, server_id, created_at, answered_at
         FROM mcp_proposals
         WHERE group_id = ?1 AND status = 'pending'
         ORDER BY created_at DESC, id DESC"
    };

    let rows: rusqlite::Result<Vec<_>> = (|| {
        let mut stmt = conn.prepare(sql)?;
        let iter = stmt.query_map([&group_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, String>(10)?,
                r.get::<_, Option<String>>(11)?,
                r.get::<_, String>(12)?,
                r.get::<_, Option<String>>(13)?,
            ))
        })?;
        iter.collect()
    })();

    let raw_rows = match rows {
        Ok(r) => r,
        Err(err) => return db_error(err),
    };

    let mut proposals = Vec::with_capacity(raw_rows.len());
    for (
        id,
        gid,
        bot_id,
        name,
        transport,
        command,
        args_json,
        url,
        secret_specs_json,
        summary,
        status_str,
        server_id,
        created_at,
        answered_at,
    ) in raw_rows
    {
        match build_card(
            &conn,
            id,
            gid,
            bot_id,
            name,
            transport,
            command,
            args_json,
            url,
            &secret_specs_json,
            summary,
            &status_str,
            server_id,
            created_at,
            answered_at,
        ) {
            Ok(card) => proposals.push(card),
            Err(err) => return db_error(err),
        }
    }

    (StatusCode::OK, Json(McpProposals { proposals })).into_response()
}

/// `POST /api/mcp-proposals/{id}/accept`
pub(crate) async fn accept(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(user): Extension<CurrentUser>,
    Json(body): Json<AcceptMcpProposalBody>,
) -> Response {
    let conn = lock_db(&state);
    let card = match load_card_by_id(&conn, &id) {
        Ok(Some(c)) => c,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, host_text::MCP_PROPOSAL_NOT_FOUND);
        }
        Err(err) => return db_error(err),
    };

    match bros::owned_by(&conn, &card.bot_id, &user) {
        Ok(Some(true)) => {}
        Ok(_) => {
            let owner = users::owner_of(&conn, &card.bot_id).unwrap_or((None, None));
            return bros::not_owner(owner);
        }
        Err(err) => return db_error(err),
    }

    if card.status != McpProposalStatus::Pending {
        return error_response(
            StatusCode::CONFLICT,
            host_text::MCP_PROPOSAL_ALREADY_ANSWERED,
        );
    }

    // Verify all required secret slots from `secret_specs` were provided with non-empty values.
    let provided_non_empty: HashSet<String> = body
        .secrets
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter(|s| {
            s.key
                .as_ref()
                .and_then(|o| o.as_deref())
                .is_some_and(|v| !v.trim().is_empty())
        })
        .map(|s| s.name.trim().to_string())
        .collect();
    for spec in &card.secret_specs {
        if spec.required && !provided_non_empty.contains(spec.name.trim()) {
            return error_response(StatusCode::BAD_REQUEST, host_text::SECRET_VALUE_REQUIRED);
        }
    }

    let create_req = CreateMcpServer {
        name: card.name.clone(),
        transport: card.transport.clone(),
        command: card.command.clone(),
        args: card.args.clone(),
        url: card.url.clone(),
        secrets: body.secrets,
        enabled: Some(true),
    };
    let attach_group = if body.attach_to_group.unwrap_or(true) {
        Some(card.group_id.as_str())
    } else {
        None
    };
    let approve_stdio = body.approve_stdio_command.unwrap_or(false);

    let server =
        match mcp::create_server_from_proposal(&conn, create_req, approve_stdio, attach_group) {
            Ok(Ok(srv)) => srv,
            Ok(Err((status, msg))) => return error_response(status, msg),
            Err(err) => return db_error(err),
        };

    let now = now_rfc3339();
    if let Err(err) = conn.execute(
        "UPDATE mcp_proposals
         SET status = 'installed', server_id = ?1, answered_at = ?2
         WHERE id = ?3",
        params![server.id, now, id],
    ) {
        return db_error(err);
    }

    let proposal = match load_card_by_id(&conn, &id) {
        Ok(Some(p)) => p,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, host_text::MCP_PROPOSAL_NOT_FOUND)
        }
        Err(err) => return db_error(err),
    };

    (
        StatusCode::OK,
        Json(AcceptMcpProposalResponse { proposal, server }),
    )
        .into_response()
}

/// `POST /api/mcp-proposals/{id}/dismiss`
pub(crate) async fn dismiss(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    let conn = lock_db(&state);
    let card = match load_card_by_id(&conn, &id) {
        Ok(Some(c)) => c,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, host_text::MCP_PROPOSAL_NOT_FOUND);
        }
        Err(err) => return db_error(err),
    };

    match bros::owned_by(&conn, &card.bot_id, &user) {
        Ok(Some(true)) => {}
        Ok(_) => {
            let owner = users::owner_of(&conn, &card.bot_id).unwrap_or((None, None));
            return bros::not_owner(owner);
        }
        Err(err) => return db_error(err),
    }

    if card.status != McpProposalStatus::Pending {
        return error_response(
            StatusCode::CONFLICT,
            host_text::MCP_PROPOSAL_ALREADY_ANSWERED,
        );
    }

    let now = now_rfc3339();
    if let Err(err) = conn.execute(
        "UPDATE mcp_proposals SET status = 'dismissed', answered_at = ?1 WHERE id = ?2",
        params![now, id],
    ) {
        return db_error(err);
    }

    match load_card_by_id(&conn, &id) {
        Ok(Some(updated)) => (StatusCode::OK, Json(updated)).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, host_text::MCP_PROPOSAL_NOT_FOUND),
        Err(err) => db_error(err),
    }
}
