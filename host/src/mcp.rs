//! MCP server configuration. The host is the MCP client; this module stores
//! servers and lists their tools. Stdio servers must have their command
//! approved before `/test`, `/tools`, or a later model-loop registration
//! starts the process.

use crate::extract::Json;
use crate::extract::Path as AxumPath;
use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use robroz_contract::{
    CreateMcpServer, McpCommandNotApproved, McpSecretIn, McpSecretInput, McpSecretPublic,
    McpServer, McpServers, McpTestResult, McpTool, McpTools, UpdateMcpServer,
};
use robroz_mcp::{ConnectConfig, McpConnector, RmcpConnector, TransportKind};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

use crate::{db_error, error_response, group_exists, lock_db, new_id, now_rfc3339, AppState};

const NAME_TAKEN: &str = robroz_contract::host_text::NAME_TAKEN;
const NOT_FOUND: &str = robroz_contract::host_text::MCP_SERVER_NOT_FOUND;
const GROUP_NOT_FOUND: &str = robroz_contract::host_text::GROUP_NOT_FOUND;
const NAME_MAX: usize = 80;
const SECRET_NAME_MAX: usize = 64;

pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS mcp_servers (
        id TEXT PRIMARY KEY,
        name TEXT NOT NULL UNIQUE,
        transport TEXT NOT NULL,
        command TEXT,
        args TEXT,
        url TEXT,
        secrets TEXT NOT NULL DEFAULT '[]',
        enabled INTEGER NOT NULL DEFAULT 1,
        tool_count INTEGER,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS group_mcp (
        group_id TEXT NOT NULL,
        server_id TEXT NOT NULL,
        created_at TEXT NOT NULL,
        PRIMARY KEY (group_id, server_id)
    );
";

pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(SCHEMA)?;
    // Existing rows get NULL in both columns and are treated as unapproved.
    for column in ["command_fingerprint", "command_approved_at"] {
        let _ = conn.execute(
            &format!("ALTER TABLE mcp_servers ADD COLUMN {column} TEXT"),
            [],
        );
    }
    Ok(())
}

fn command_fingerprint(command: &str, args: &[String]) -> String {
    let payload = serde_json::to_string(&(command, args)).expect("fingerprint json");
    robroz_policy::action_hash(&payload)
}

fn current_fingerprint(command: Option<&str>, args: &[String]) -> Option<String> {
    command.map(|command| command_fingerprint(command, args))
}

#[derive(Debug, Clone)]
struct Secret {
    name: String,
    placement: McpSecretIn,
    value: String,
}

impl Secret {
    fn public(&self) -> McpSecretPublic {
        McpSecretPublic {
            name: self.name.clone(),
            placement: self.placement,
            has_key: !self.value.is_empty(),
            key_last4: last4(&self.value),
        }
    }
}

fn last4(value: &str) -> Option<String> {
    if value.is_empty() {
        return None;
    }
    let n = value.chars().count();
    Some(value.chars().skip(n.saturating_sub(4)).collect())
}

#[derive(Debug, Clone)]
struct Row {
    id: String,
    name: String,
    transport: String,
    command: Option<String>,
    args: Vec<String>,
    url: Option<String>,
    secrets: Vec<Secret>,
    enabled: bool,
    tool_count: Option<u32>,
    created_at: String,
    updated_at: String,
    command_fingerprint: Option<String>,
    command_approved_at: Option<String>,
}

impl Row {
    fn public(&self) -> McpServer {
        McpServer {
            id: self.id.clone(),
            name: self.name.clone(),
            transport: self.transport.clone(),
            command: self.command.clone(),
            args: if self.transport == "stdio" {
                Some(self.args.clone())
            } else {
                None
            },
            url: self.url.clone(),
            secrets: self.secrets.iter().map(Secret::public).collect(),
            enabled: self.enabled,
            tool_count: self.tool_count,
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
            command_approved: if self.transport == "stdio" {
                Some(self.command_is_approved())
            } else {
                None
            },
            command_approved_at: if self.transport == "stdio" && self.command_is_approved() {
                self.command_approved_at.clone()
            } else {
                None
            },
        }
    }

    fn command_is_approved(&self) -> bool {
        if self.transport != "stdio" {
            return true;
        }
        let Some(command) = self.command.as_deref() else {
            return false;
        };
        self.command_fingerprint.as_deref()
            == Some(command_fingerprint(command, &self.args).as_str())
    }

    fn connect_config(&self) -> Result<ConnectConfig, String> {
        let kind = parse_transport(&self.transport)
            .ok_or_else(|| robroz_contract::host_text::BAD_TRANSPORT.to_string())?;
        let mut env = Vec::new();
        let mut headers = Vec::new();
        for secret in &self.secrets {
            if secret.value.is_empty() {
                continue;
            }
            match secret.placement {
                McpSecretIn::Env => env.push((secret.name.clone(), secret.value.clone())),
                McpSecretIn::Header => headers.push((secret.name.clone(), secret.value.clone())),
            }
        }
        Ok(ConnectConfig {
            transport: kind,
            command: self.command.clone(),
            args: self.args.clone(),
            url: self.url.clone(),
            env,
            headers,
        })
    }

    fn secret_values(&self) -> Vec<String> {
        self.secrets
            .iter()
            .map(|s| s.value.clone())
            .filter(|v| !v.is_empty())
            .collect()
    }
}

/// Returns a 409 body when this stdio server would start an unapproved command.
/// HTTP servers are never blocked by command approval.
fn unapproved_stdio_command(row: &Row) -> Option<McpCommandNotApproved> {
    if row.transport != "stdio" || row.command_is_approved() {
        return None;
    }
    Some(McpCommandNotApproved::new(
        row.command.clone().unwrap_or_default(),
        row.args.clone(),
    ))
}

fn command_not_approved_response(row: &Row) -> Option<Response> {
    unapproved_stdio_command(row).map(|denied| (StatusCode::CONFLICT, Json(denied)).into_response())
}

fn parse_transport(raw: &str) -> Option<TransportKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "stdio" => Some(TransportKind::Stdio),
        "http" => Some(TransportKind::Http),
        _ => None,
    }
}

fn transport_str(kind: TransportKind) -> &'static str {
    match kind {
        TransportKind::Stdio => "stdio",
        TransportKind::Http => "http",
    }
}

fn is_unique_violation(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(rusqlite::ErrorCode::ConstraintViolation)
    )
}

fn body_error(_rejection: JsonRejection) -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        robroz_contract::host_text::BAD_REQUEST_FORMAT,
    )
}

fn clean_name(raw: &str) -> Result<String, &'static str> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(robroz_contract::host_text::NEED_NAME);
    }
    if name.chars().count() > NAME_MAX {
        return Err(robroz_contract::host_text::NAME_MAX_80);
    }
    if name.contains('\n') || name.contains('\r') {
        return Err(robroz_contract::host_text::NAME_ONE_LINE);
    }
    Ok(name.to_string())
}

fn clean_command(raw: &str) -> Result<String, &'static str> {
    let command = raw.trim();
    if command.is_empty() {
        return Err(robroz_contract::host_text::NEED_COMMAND);
    }
    if command.contains('\0') {
        return Err(robroz_contract::host_text::COMMAND_INVALID);
    }
    Ok(command.to_string())
}

/// Split an identifier (flag name, query param, header name, or env var)
/// into lowercase alphanumeric words across `-`, `_`, `.`, `:`, and camelCase
/// boundaries so `api_key`, `apiKey`, `X-API-Key`, and `ACCESS_TOKEN` all
/// tokenize consistently without matching unrelated words like `author` or `keyboard`.
fn split_identifier_words(raw: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut prev_lower = false;
    for ch in raw.chars() {
        if !ch.is_ascii_alphanumeric() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            prev_lower = false;
            continue;
        }
        if ch.is_ascii_uppercase() && prev_lower && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        current.push(ch.to_ascii_lowercase());
        prev_lower = ch.is_ascii_lowercase();
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn is_secret_key_name(raw: &str) -> bool {
    let words = split_identifier_words(raw);
    if words.is_empty() {
        return false;
    }
    const SECRET_WORDS: &[&str] = &[
        "apikey",
        "token",
        "secret",
        "secrets",
        "password",
        "passwd",
        "pwd",
        "auth",
        "authorization",
        "credential",
        "credentials",
        "bearer",
        "jwt",
        "pat",
        "passphrase",
        "cookie",
        "sessionid",
        "sig",
        "signature",
    ];
    if words.iter().any(|w| SECRET_WORDS.contains(&w.as_str())) {
        return true;
    }
    if words.len() == 1 && words[0] == "key" {
        return true;
    }
    const KEY_QUALIFIERS: &[&str] = &[
        "api",
        "access",
        "auth",
        "secret",
        "private",
        "client",
        "app",
        "signing",
        "session",
        "subscription",
        "x",
        "master",
        "admin",
        "service",
        "mcp",
        "bot",
        "openai",
        "anthropic",
        "github",
        "gitlab",
        "slack",
        "stripe",
        "aws",
        "gcp",
        "azure",
        "bearer",
    ];
    words.iter().any(|w| w == "key") && words.iter().any(|w| KEY_QUALIFIERS.contains(&w.as_str()))
}

/// Environment-variable placeholder references (`$TOKEN`, `${TOKEN}`, `%TOKEN%`)
/// do not embed plaintext secrets and remain allowed in stdio args.
fn is_env_placeholder(raw: &str) -> bool {
    let mut v = raw.trim();
    let lower = v.to_ascii_lowercase();
    for scheme in ["bearer ", "basic "] {
        if lower.starts_with(scheme) {
            v = v[scheme.len()..].trim();
            break;
        }
    }
    if let Some(rest) = v.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    }
    if let Some(rest) = v.strip_prefix('$') {
        return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    }
    if let Some(rest) = v.strip_prefix('%').and_then(|s| s.strip_suffix('%')) {
        return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    }
    false
}

fn looks_like_secret_value(raw: &str) -> bool {
    let v = raw.trim();
    if v.is_empty() || is_env_placeholder(v) {
        return false;
    }
    let lower = v.to_ascii_lowercase();
    for scheme in ["bearer ", "basic "] {
        if let Some(rest) = lower.strip_prefix(scheme) {
            let token = rest.trim();
            if !token.is_empty() && !is_env_placeholder(token) {
                return true;
            }
        }
    }
    if v.starts_with("-----BEGIN ") {
        return true;
    }
    // JWT (`eyJ<header>.<payload>.<sig>`)
    if v.starts_with("eyJ") && v.len() >= 24 && v.split('.').count() == 3 {
        return true;
    }
    // AWS access key id (`AKIA...` / `ASIA...`, 20 uppercase alphanumerics)
    if (v.starts_with("AKIA") || v.starts_with("ASIA"))
        && v.len() == 20
        && v.chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    {
        return true;
    }
    // Well-known provider secret prefixes with a minimum length to avoid false positives
    const PREFIXES: &[(&str, usize)] = &[
        ("sk-", 16),
        ("sk_live_", 16),
        ("sk_test_", 16),
        ("rk_live_", 16),
        ("pk_live_", 16),
        ("ghp_", 16),
        ("gho_", 16),
        ("ghu_", 16),
        ("ghs_", 16),
        ("ghr_", 16),
        ("github_pat_", 20),
        ("glpat-", 16),
        ("xoxb-", 16),
        ("xoxp-", 16),
        ("xoxa-", 16),
        ("xoxr-", 16),
        ("xoxs-", 16),
        ("AIza", 20),
        ("hf_", 16),
        ("npm_", 16),
        ("pypi-", 16),
        ("sbp_", 16),
        ("ntn_", 16),
        ("secret_", 16),
    ];
    PREFIXES
        .iter()
        .any(|(prefix, min_len)| v.starts_with(prefix) && v.len() >= *min_len)
}

fn check_kv_pair(key: &str, value: &str) -> bool {
    let val = value.trim();
    if val.is_empty() || is_env_placeholder(val) {
        return false;
    }
    is_secret_key_name(key) || looks_like_secret_value(val)
}

fn validate_url_no_secrets(raw_url: &str) -> Result<(), &'static str> {
    if let Ok(parsed) = url::Url::parse(raw_url) {
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(robroz_contract::host_text::MCP_URL_HAS_SECRET);
        }
        for (k, v) in parsed.query_pairs() {
            if check_kv_pair(&k, &v) {
                return Err(robroz_contract::host_text::MCP_URL_HAS_SECRET);
            }
        }
        if let Some(fragment) = parsed.fragment() {
            for part in fragment.split('&') {
                if let Some((k, v)) = part.split_once('=') {
                    if check_kv_pair(k, v) {
                        return Err(robroz_contract::host_text::MCP_URL_HAS_SECRET);
                    }
                } else if looks_like_secret_value(part) {
                    return Err(robroz_contract::host_text::MCP_URL_HAS_SECRET);
                }
            }
        }
        if let Some(segments) = parsed.path_segments() {
            for seg in segments {
                if looks_like_secret_value(seg) {
                    return Err(robroz_contract::host_text::MCP_URL_HAS_SECRET);
                }
            }
        }
    } else if looks_like_secret_value(raw_url) {
        return Err(robroz_contract::host_text::MCP_URL_HAS_SECRET);
    }
    Ok(())
}

fn header_line_has_secret(raw: &str) -> bool {
    if let Some((name, val)) = raw.split_once(':') {
        return check_kv_pair(name, val);
    }
    looks_like_secret_value(raw)
}

fn is_header_flag(arg: &str) -> bool {
    matches!(arg, "-H" | "--header" | "--headers")
}

fn validate_args_no_secrets(args: &[String]) -> Result<(), &'static str> {
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].trim();
        if arg.is_empty() {
            i += 1;
            continue;
        }
        // Check embedded HTTP URLs passed to stdio bridges (e.g. `mcp-remote https://...?api_key=...`).
        if (arg.starts_with("http://") || arg.starts_with("https://"))
            && validate_url_no_secrets(arg).is_err()
        {
            return Err(robroz_contract::host_text::MCP_ARGS_HAVE_SECRET);
        }
        if looks_like_secret_value(arg) {
            return Err(robroz_contract::host_text::MCP_ARGS_HAVE_SECRET);
        }
        // `--flag=value`, `-H=Authorization: ...`, or `ENV_VAR=value`
        if let Some((lhs, rhs)) = arg.split_once('=') {
            if is_header_flag(lhs) {
                if header_line_has_secret(rhs) {
                    return Err(robroz_contract::host_text::MCP_ARGS_HAVE_SECRET);
                }
            } else {
                let key = lhs.trim_start_matches('-');
                if check_kv_pair(key, rhs) {
                    return Err(robroz_contract::host_text::MCP_ARGS_HAVE_SECRET);
                }
            }
            if (rhs.starts_with("http://") || rhs.starts_with("https://"))
                && validate_url_no_secrets(rhs).is_err()
            {
                return Err(robroz_contract::host_text::MCP_ARGS_HAVE_SECRET);
            }
            i += 1;
            continue;
        }
        // Two-arg form: `-H "Authorization: Bearer ..."`, `--api-key <val>`, etc.
        if arg.starts_with('-') {
            if let Some(next) = args.get(i + 1).map(|s| s.trim()) {
                if is_header_flag(arg) && header_line_has_secret(next) {
                    return Err(robroz_contract::host_text::MCP_ARGS_HAVE_SECRET);
                }
                let flag_name = arg.trim_start_matches('-');
                if !next.is_empty()
                    && !next.starts_with('-')
                    && !is_env_placeholder(next)
                    && is_secret_key_name(flag_name)
                {
                    return Err(robroz_contract::host_text::MCP_ARGS_HAVE_SECRET);
                }
            }
        }
        i += 1;
    }
    Ok(())
}

fn clean_args(args: Vec<String>) -> Result<Vec<String>, &'static str> {
    if args.iter().any(|a| a.contains(' ')) {
        return Err(robroz_contract::host_text::ARGS_INVALID);
    }
    validate_args_no_secrets(&args)?;
    Ok(args)
}

fn clean_url(raw: &str) -> Result<String, &'static str> {
    let url = raw.trim();
    if url.is_empty() {
        return Err(robroz_contract::host_text::NEED_URL);
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(robroz_contract::host_text::URL_NEEDS_HTTP);
    }
    validate_url_no_secrets(url)?;
    Ok(url.to_string())
}

fn clean_secret_name(raw: &str) -> Result<String, &'static str> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(robroz_contract::host_text::NEED_SECRET_NAME);
    }
    if name.chars().count() > SECRET_NAME_MAX {
        return Err(robroz_contract::host_text::SECRET_NAME_MAX);
    }
    if name.chars().any(char::is_whitespace) {
        return Err(robroz_contract::host_text::SECRET_NAME_WHITESPACE);
    }
    Ok(name.to_string())
}

fn default_placement(kind: TransportKind, given: Option<McpSecretIn>) -> McpSecretIn {
    given.unwrap_or(match kind {
        TransportKind::Stdio => McpSecretIn::Env,
        TransportKind::Http => McpSecretIn::Header,
    })
}

fn parse_args(raw: Option<&str>) -> Vec<String> {
    raw.and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default()
}

fn parse_secrets(raw: &str) -> Vec<Secret> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    items
        .into_iter()
        .filter_map(|item| {
            let name = item.get("name")?.as_str()?.to_string();
            let placement = item
                .get("in")
                .and_then(Value::as_str)
                .and_then(McpSecretIn::parse)
                .unwrap_or(McpSecretIn::Env);
            let value = item
                .get("value")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            Some(Secret {
                name,
                placement,
                value,
            })
        })
        .collect()
}

fn secrets_json(secrets: &[Secret]) -> String {
    let items: Vec<Value> = secrets
        .iter()
        .map(|s| {
            serde_json::json!({
                "name": s.name,
                "in": s.placement.as_str(),
                "value": s.value,
            })
        })
        .collect();
    serde_json::to_string(&items).unwrap_or_else(|_| "[]".into())
}

fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    let args_raw: Option<String> = row.get(4)?;
    let secrets_raw: String = row.get(6)?;
    let tool_count: Option<i64> = row.get(8)?;
    let enabled: i64 = row.get(7)?;
    Ok(Row {
        id: row.get(0)?,
        name: row.get(1)?,
        transport: row.get(2)?,
        command: row.get(3)?,
        args: parse_args(args_raw.as_deref()),
        url: row.get(5)?,
        secrets: parse_secrets(&secrets_raw),
        enabled: enabled != 0,
        tool_count: tool_count.map(|n| n as u32),
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
        command_fingerprint: row.get(11)?,
        command_approved_at: row.get(12)?,
    })
}

const SELECT: &str = "SELECT id, name, transport, command, args, url, secrets, enabled, tool_count, created_at, updated_at, command_fingerprint, command_approved_at
     FROM mcp_servers";

fn load_by_id(conn: &Connection, id: &str) -> rusqlite::Result<Option<Row>> {
    conn.query_row(&format!("{SELECT} WHERE id = ?1"), [id], from_row)
        .optional()
}

fn list_all(conn: &Connection) -> rusqlite::Result<Vec<Row>> {
    let mut stmt = conn.prepare(&format!("{SELECT} ORDER BY updated_at DESC, id DESC"))?;
    let rows = stmt.query_map([], from_row)?;
    rows.collect()
}

fn list_enabled_for_group(conn: &Connection, group_id: &str) -> rusqlite::Result<Vec<Row>> {
    let mut stmt = conn.prepare(
        "SELECT mcp_servers.id, mcp_servers.name, mcp_servers.transport, mcp_servers.command, mcp_servers.args,
                mcp_servers.url, mcp_servers.secrets, mcp_servers.enabled, mcp_servers.tool_count,
                mcp_servers.created_at, mcp_servers.updated_at, mcp_servers.command_fingerprint,
                mcp_servers.command_approved_at
         FROM mcp_servers
         JOIN group_mcp g ON g.server_id = mcp_servers.id
         WHERE g.group_id = ?1
         ORDER BY mcp_servers.updated_at DESC, mcp_servers.id DESC",
    )?;
    let rows = stmt.query_map([group_id], from_row)?;
    rows.collect()
}

/// A server that is both globally enabled and turned on for this group.
pub(crate) struct ReadyServer {
    pub id: String,
    pub name: String,
    pub group_id: String,
    pub config: robroz_mcp::ConnectConfig,
}

pub(crate) fn ready_servers_for_group(
    conn: &Connection,
    group_id: &str,
) -> rusqlite::Result<Vec<ReadyServer>> {
    let rows = list_enabled_for_group(conn, group_id)?;
    let mut out = Vec::new();
    for row in rows {
        if !row.enabled {
            continue;
        }
        if unapproved_stdio_command(&row).is_some() {
            eprintln!("mcp: skip server {} (command not approved)", row.id);
            continue;
        }
        match row.connect_config() {
            Ok(config) => out.push(ReadyServer {
                id: row.id,
                name: row.name,
                group_id: group_id.to_string(),
                config,
            }),
            Err(err) => {
                eprintln!("mcp: skip server {} ({err})", row.id);
            }
        }
    }
    Ok(out)
}

fn insert_row(conn: &Connection, row: &Row) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO mcp_servers (id, name, transport, command, args, url, secrets, enabled, tool_count, created_at, updated_at, command_fingerprint, command_approved_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            row.id,
            row.name,
            row.transport,
            row.command,
            serde_json::to_string(&row.args).unwrap_or_else(|_| "[]".into()),
            row.url,
            secrets_json(&row.secrets),
            if row.enabled { 1 } else { 0 },
            row.tool_count.map(|n| n as i64),
            row.created_at,
            row.updated_at,
            row.command_fingerprint,
            row.command_approved_at,
        ],
    )?;
    Ok(())
}

fn update_row(conn: &Connection, row: &Row) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE mcp_servers SET name = ?1, transport = ?2, command = ?3, args = ?4, url = ?5,
             secrets = ?6, enabled = ?7, tool_count = ?8, updated_at = ?9,
             command_fingerprint = ?10, command_approved_at = ?11
         WHERE id = ?12",
        params![
            row.name,
            row.transport,
            row.command,
            serde_json::to_string(&row.args).unwrap_or_else(|_| "[]".into()),
            row.url,
            secrets_json(&row.secrets),
            if row.enabled { 1 } else { 0 },
            row.tool_count.map(|n| n as i64),
            row.updated_at,
            row.command_fingerprint,
            row.command_approved_at,
            row.id,
        ],
    )?;
    Ok(())
}

fn secrets_from_input(
    kind: TransportKind,
    inputs: &[McpSecretInput],
    existing: &[Secret],
) -> Result<Vec<Secret>, &'static str> {
    let mut out = existing.to_vec();
    for input in inputs {
        let name = clean_secret_name(&input.name)?;
        let placement = default_placement(kind, input.placement);
        match &input.key {
            None => {
                if let Some(found) = out.iter_mut().find(|s| s.name == name) {
                    found.placement = placement;
                } else {
                    return Err(robroz_contract::host_text::NEED_SECRET_VALUE);
                }
            }
            Some(None) => {
                out.retain(|s| s.name != name);
            }
            Some(Some(value)) => {
                if value.is_empty() {
                    return Err(robroz_contract::host_text::KEY_EMPTY);
                }
                if let Some(found) = out.iter_mut().find(|s| s.name == name) {
                    found.placement = placement;
                    found.value = value.clone();
                } else {
                    out.push(Secret {
                        name,
                        placement,
                        value: value.clone(),
                    });
                }
            }
        }
    }
    Ok(out)
}

fn build_create(body: CreateMcpServer) -> Result<Row, &'static str> {
    let name = clean_name(&body.name)?;
    let kind = parse_transport(&body.transport).ok_or(robroz_contract::host_text::BAD_TRANSPORT)?;
    let (command, args, url) = match kind {
        TransportKind::Stdio => {
            let command = clean_command(body.command.as_deref().unwrap_or(""))?;
            let args = clean_args(body.args.unwrap_or_default())?;
            (Some(command), args, None)
        }
        TransportKind::Http => {
            let url = clean_url(body.url.as_deref().unwrap_or(""))?;
            (None, Vec::new(), Some(url))
        }
    };
    let secrets = secrets_from_input(kind, body.secrets.as_deref().unwrap_or(&[]), &[])?;
    let now = now_rfc3339();
    Ok(Row {
        id: new_id(),
        name,
        transport: transport_str(kind).to_string(),
        command,
        args,
        url,
        secrets,
        enabled: body.enabled.unwrap_or(true),
        tool_count: None,
        created_at: now.clone(),
        updated_at: now,
        command_fingerprint: None,
        command_approved_at: None,
    })
}

fn apply_patch(row: &mut Row, patch: UpdateMcpServer) -> Result<(), &'static str> {
    let approved_fp = row.command_fingerprint.clone();
    if let Some(name) = patch.name {
        row.name = clean_name(&name)?;
    }
    if let Some(transport) = patch.transport {
        let kind = parse_transport(&transport).ok_or(robroz_contract::host_text::BAD_TRANSPORT)?;
        row.transport = transport_str(kind).to_string();
        match kind {
            TransportKind::Stdio => row.url = None,
            TransportKind::Http => {
                row.command = None;
                row.args = Vec::new();
            }
        }
    }
    let kind = parse_transport(&row.transport).ok_or(robroz_contract::host_text::BAD_TRANSPORT)?;
    if let Some(command) = patch.command {
        match command {
            None => row.command = None,
            Some(value) => row.command = Some(clean_command(&value)?),
        }
    }
    if let Some(args) = patch.args {
        row.args = clean_args(args)?;
    }
    if let Some(url) = patch.url {
        match url {
            None => row.url = None,
            Some(value) => row.url = Some(clean_url(&value)?),
        }
    }
    match kind {
        TransportKind::Stdio => {
            if row.command.as_deref().unwrap_or("").is_empty() {
                return Err(robroz_contract::host_text::NEED_COMMAND);
            }
            row.url = None;
        }
        TransportKind::Http => {
            if row.url.as_deref().unwrap_or("").is_empty() {
                return Err(robroz_contract::host_text::NEED_URL);
            }
            row.command = None;
            row.args = Vec::new();
        }
    }
    if let Some(inputs) = patch.secrets {
        row.secrets = secrets_from_input(kind, &inputs, &row.secrets)?;
    }
    if let Some(enabled) = patch.enabled {
        row.enabled = enabled;
    }
    if row.transport != "stdio"
        || approved_fp.as_deref()
            != current_fingerprint(row.command.as_deref(), &row.args).as_deref()
    {
        row.command_fingerprint = None;
        row.command_approved_at = None;
    }
    row.updated_at = now_rfc3339();
    Ok(())
}

fn redact(err: &str, secrets: &[String]) -> String {
    let mut out = err.to_string();
    for secret in secrets {
        if !secret.is_empty() && out.contains(secret) {
            out = out.replace(secret, "***");
        }
    }
    out
}

async fn list_tools_now(row: &Row) -> Result<Vec<robroz_mcp::ListedTool>, String> {
    let cfg = row.connect_config()?;
    let secrets = row.secret_values();
    let join = tokio::spawn(async move { RmcpConnector.list_tools(&cfg).await });
    match join.await {
        Ok(Ok(tools)) => Ok(tools),
        Ok(Err(err)) => Err(redact(&err, &secrets)),
        Err(err) => Err(format!(
            "{}{err}",
            robroz_contract::host_text::CONNECTION_LOST_PREFIX
        )),
    }
}

pub(crate) async fn list_servers(State(state): State<AppState>) -> Response {
    let conn = lock_db(&state);
    match list_all(&conn) {
        Ok(rows) => {
            let servers = rows.iter().map(Row::public).collect();
            (StatusCode::OK, Json(McpServers { servers })).into_response()
        }
        Err(err) => db_error(err),
    }
}

/// Upsert a single secret slot on an existing MCP server (used by Wave 3 P2-1
/// `POST /api/secret-requests/{id}/submit`). Returns `key_last4` on success;
/// never returns or logs the secret value.
pub(crate) fn upsert_server_secret(
    conn: &Connection,
    server_id: &str,
    secret_name: &str,
    value: &str,
) -> rusqlite::Result<Result<Option<String>, (StatusCode, &'static str)>> {
    let Some(mut row) = load_by_id(conn, server_id)? else {
        return Ok(Err((StatusCode::NOT_FOUND, NOT_FOUND)));
    };
    let trimmed_name = secret_name.trim();
    if trimmed_name.is_empty() {
        return Ok(Err((
            StatusCode::BAD_REQUEST,
            robroz_contract::host_text::NEED_NAME,
        )));
    }
    if let Some(existing) = row.secrets.iter_mut().find(|s| s.name == trimmed_name) {
        existing.value = value.to_string();
    } else {
        let placement = if row.transport == "http" {
            McpSecretIn::Header
        } else {
            McpSecretIn::Env
        };
        row.secrets.push(Secret {
            name: trimmed_name.to_string(),
            placement,
            value: value.to_string(),
        });
    }
    row.updated_at = now_rfc3339();
    update_row(conn, &row)?;
    Ok(Ok(last4(value)))
}

/// Create an MCP server from an accepted in-chat proposal (Wave 3 P2-1).
/// Reuses `build_create` (`#235` secret validation + transport/URL checks) and
/// marks stdio commands approved only when `approve_stdio_command` is true.
pub(crate) fn create_server_from_proposal(
    conn: &Connection,
    body: CreateMcpServer,
    approve_stdio_command: bool,
    attach_group_id: Option<&str>,
) -> rusqlite::Result<Result<McpServer, (StatusCode, &'static str)>> {
    let mut row = match build_create(body) {
        Ok(row) => row,
        Err(msg) => return Ok(Err((StatusCode::BAD_REQUEST, msg))),
    };
    if row.transport == "stdio" && approve_stdio_command {
        row.command_fingerprint = current_fingerprint(row.command.as_deref(), &row.args);
        row.command_approved_at = Some(now_rfc3339());
    }
    match insert_row(conn, &row) {
        Ok(()) => {}
        Err(err) if is_unique_violation(&err) => {
            return Ok(Err((StatusCode::CONFLICT, NAME_TAKEN)));
        }
        Err(err) => return Err(err),
    }
    if let Some(group_id) = attach_group_id {
        conn.execute(
            "INSERT OR IGNORE INTO group_mcp (group_id, server_id, created_at) VALUES (?1, ?2, ?3)",
            params![group_id, row.id, now_rfc3339()],
        )?;
    }
    Ok(Ok(row.public()))
}

pub(crate) async fn create_server(
    State(state): State<AppState>,
    body: Result<axum::Json<CreateMcpServer>, JsonRejection>,
) -> Response {
    let axum::Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return body_error(rejection),
    };
    let row = match build_create(body) {
        Ok(row) => row,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, msg),
    };
    let conn = lock_db(&state);
    let result = insert_row(&conn, &row);
    drop(conn);
    match result {
        Ok(()) => (StatusCode::CREATED, Json(row.public())).into_response(),
        Err(err) if is_unique_violation(&err) => error_response(StatusCode::CONFLICT, NAME_TAKEN),
        Err(err) => db_error(err),
    }
}

pub(crate) async fn patch_server(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    body: Result<axum::Json<UpdateMcpServer>, JsonRejection>,
) -> Response {
    let axum::Json(patch) = match body {
        Ok(body) => body,
        Err(rejection) => return body_error(rejection),
    };
    let conn = lock_db(&state);
    let result = (|| {
        let Some(mut row) = load_by_id(&conn, &id)? else {
            return Ok(Err((StatusCode::NOT_FOUND, NOT_FOUND)));
        };
        if let Err(msg) = apply_patch(&mut row, patch) {
            return Ok(Err((StatusCode::BAD_REQUEST, msg)));
        }
        match update_row(&conn, &row) {
            Ok(()) => Ok(Ok(row)),
            Err(err) if is_unique_violation(&err) => Ok(Err((StatusCode::CONFLICT, NAME_TAKEN))),
            Err(err) => Err(err),
        }
    })();
    drop(conn);
    if matches!(result, Ok(Ok(_))) {
        // The next task starts the server with the new config. Stop the old
        // process now rather than when it idles out.
        state.mcp.evict(&id);
    }
    match result {
        Ok(Ok(row)) => (StatusCode::OK, Json(row.public())).into_response(),
        Ok(Err((status, msg))) => error_response(status, msg),
        Err(err) => db_error(err),
    }
}

pub(crate) async fn delete_server(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let conn = lock_db(&state);
    let result = (|| {
        if load_by_id(&conn, &id)?.is_none() {
            return Ok(Err((StatusCode::NOT_FOUND, NOT_FOUND)));
        }
        conn.execute("DELETE FROM group_mcp WHERE server_id = ?1", [&id])?;
        conn.execute("DELETE FROM mcp_servers WHERE id = ?1", [&id])?;
        Ok::<_, rusqlite::Error>(Ok(()))
    })();
    drop(conn);
    if matches!(result, Ok(Ok(()))) {
        state.mcp.evict(&id);
    }
    match result {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err((status, msg))) => error_response(status, msg),
        Err(err) => db_error(err),
    }
}

pub(crate) async fn list_tools(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let loaded = {
        let conn = lock_db(&state);
        load_by_id(&conn, &id)
    };
    let row = match loaded {
        Ok(Some(row)) => row,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, NOT_FOUND),
        Err(err) => return db_error(err),
    };
    if let Some(response) = command_not_approved_response(&row) {
        return response;
    }
    match list_tools_now(&row).await {
        Ok(tools) => {
            let count = tools.len() as u32;
            {
                let conn = lock_db(&state);
                let _ = conn.execute(
                    "UPDATE mcp_servers SET tool_count = ?1, updated_at = ?2 WHERE id = ?3",
                    params![count as i64, now_rfc3339(), row.id],
                );
            }
            let body = McpTools {
                tools: tools
                    .into_iter()
                    .map(|t| {
                        let needs_approval = t.needs_approval();
                        McpTool {
                            name: t.name,
                            description: t.description,
                            needs_approval,
                        }
                    })
                    .collect(),
            };
            (StatusCode::OK, Json(body)).into_response()
        }
        Err(err) => error_response(StatusCode::BAD_GATEWAY, &err),
    }
}

pub(crate) async fn test_connection(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let loaded = {
        let conn = lock_db(&state);
        load_by_id(&conn, &id)
    };
    let row = match loaded {
        Ok(Some(row)) => row,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, NOT_FOUND),
        Err(err) => return db_error(err),
    };
    if let Some(response) = command_not_approved_response(&row) {
        return response;
    }
    let result = match list_tools_now(&row).await {
        Ok(tools) => {
            let tool_count = tools.len() as u32;
            {
                let conn = lock_db(&state);
                let _ = conn.execute(
                    "UPDATE mcp_servers SET tool_count = ?1, updated_at = ?2 WHERE id = ?3",
                    params![tool_count as i64, now_rfc3339(), row.id],
                );
            }
            McpTestResult {
                ok: true,
                error: None,
                tool_count: Some(tool_count),
            }
        }
        Err(err) => McpTestResult {
            ok: false,
            error: Some(err),
            tool_count: None,
        },
    };
    (StatusCode::OK, Json(result)).into_response()
}

const STDIO_ONLY_APPROVE: &str = robroz_contract::host_text::MCP_STDIO_ONLY_APPROVE;

pub(crate) async fn approve_command(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let conn = lock_db(&state);
    let result = (|| {
        let Some(mut row) = load_by_id(&conn, &id)? else {
            return Ok(Err((StatusCode::NOT_FOUND, NOT_FOUND)));
        };
        if row.transport != "stdio" {
            return Ok(Err((StatusCode::BAD_REQUEST, STDIO_ONLY_APPROVE)));
        }
        let Some(command) = row.command.clone() else {
            return Ok(Err((
                StatusCode::BAD_REQUEST,
                robroz_contract::host_text::NEED_COMMAND,
            )));
        };
        row.command_fingerprint = Some(command_fingerprint(&command, &row.args));
        row.command_approved_at = Some(now_rfc3339());
        row.updated_at = now_rfc3339();
        update_row(&conn, &row)?;
        Ok::<_, rusqlite::Error>(Ok(row.public()))
    })();
    drop(conn);
    match result {
        Ok(Ok(server)) => (StatusCode::OK, Json(server)).into_response(),
        Ok(Err((status, msg))) => error_response(status, msg),
        Err(err) => db_error(err),
    }
}

pub(crate) async fn list_group_mcp(
    State(state): State<AppState>,
    AxumPath(group_id): AxumPath<String>,
) -> Response {
    let conn = lock_db(&state);
    let result = (|| {
        if !group_exists(&conn, &group_id)? {
            return Ok(Err((StatusCode::NOT_FOUND, GROUP_NOT_FOUND)));
        }
        Ok(Ok(McpServers {
            servers: list_enabled_for_group(&conn, &group_id)?
                .iter()
                .map(Row::public)
                .collect(),
        }))
    })();
    drop(conn);
    match result {
        Ok(Ok(body)) => (StatusCode::OK, Json(body)).into_response(),
        Ok(Err((status, msg))) => error_response(status, msg),
        Err(err) => db_error(err),
    }
}

pub(crate) async fn get_group_mcp(
    State(state): State<AppState>,
    AxumPath((group_id, server_id)): AxumPath<(String, String)>,
) -> Response {
    let conn = lock_db(&state);
    let result = (|| {
        if !group_exists(&conn, &group_id)? {
            return Ok(Err((StatusCode::NOT_FOUND, GROUP_NOT_FOUND)));
        }
        if load_by_id(&conn, &server_id)?.is_none() {
            return Ok(Err((StatusCode::NOT_FOUND, NOT_FOUND)));
        }
        let enabled = list_enabled_for_group(&conn, &group_id)?
            .into_iter()
            .find(|s| s.id == server_id);
        Ok(Ok(enabled))
    })();
    drop(conn);
    match result {
        Ok(Ok(Some(row))) => (StatusCode::OK, Json(row.public())).into_response(),
        Ok(Ok(None)) => error_response(
            StatusCode::NOT_FOUND,
            robroz_contract::host_text::MCP_NOT_ENABLED_IN_GROUP,
        ),
        Ok(Err((status, msg))) => error_response(status, msg),
        Err(err) => db_error(err),
    }
}

pub(crate) async fn enable_group_mcp(
    State(state): State<AppState>,
    AxumPath((group_id, server_id)): AxumPath<(String, String)>,
) -> Response {
    let conn = lock_db(&state);
    let result = (|| {
        if !group_exists(&conn, &group_id)? {
            return Ok(Err((StatusCode::NOT_FOUND, GROUP_NOT_FOUND)));
        }
        if load_by_id(&conn, &server_id)?.is_none() {
            return Ok(Err((StatusCode::NOT_FOUND, NOT_FOUND)));
        }
        conn.execute(
            "INSERT OR IGNORE INTO group_mcp (group_id, server_id, created_at) VALUES (?1, ?2, ?3)",
            params![group_id, server_id, now_rfc3339()],
        )?;
        Ok::<_, rusqlite::Error>(Ok(()))
    })();
    drop(conn);
    match result {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err((status, msg))) => error_response(status, msg),
        Err(err) => db_error(err),
    }
}

pub(crate) async fn disable_group_mcp(
    State(state): State<AppState>,
    AxumPath((group_id, server_id)): AxumPath<(String, String)>,
) -> Response {
    let conn = lock_db(&state);
    let result = (|| {
        if !group_exists(&conn, &group_id)? {
            return Ok(Err((StatusCode::NOT_FOUND, GROUP_NOT_FOUND)));
        }
        if load_by_id(&conn, &server_id)?.is_none() {
            return Ok(Err((StatusCode::NOT_FOUND, NOT_FOUND)));
        }
        conn.execute(
            "DELETE FROM group_mcp WHERE group_id = ?1 AND server_id = ?2",
            params![group_id, server_id],
        )?;
        Ok::<_, rusqlite::Error>(Ok(()))
    })();
    drop(conn);
    match result {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err((status, msg))) => error_response(status, msg),
        Err(err) => db_error(err),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::Router;
    use http_body_util::BodyExt;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    fn temp_path(prefix: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn app() -> (PathBuf, Router) {
        let db = std::env::temp_dir().join(format!("robroz-mcp-{}.db", uuid::Uuid::new_v4()));
        let volumes = temp_path("robroz-mcp-vol");
        let host = crate::Host::open(&db, &volumes, "robroz-runner:local").unwrap();
        (db, host.router())
    }

    async fn http(app: &Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = app.clone().oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                panic!("response was not json: {}", String::from_utf8_lossy(&bytes))
            })
        };
        (status, value)
    }

    fn get(uri: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .unwrap()
    }

    fn json_req(method: &str, uri: &str, body: Value) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    async fn approve(app: &Router, id: &str) -> (StatusCode, Value) {
        http(
            app,
            Request::builder()
                .method("POST")
                .uri(format!("/api/mcp/servers/{id}/approve-command"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
    }

    fn spy_stdio_command() -> (PathBuf, PathBuf) {
        let dir = temp_path("robroz-mcp-spy");
        let marker = dir.join("started");
        let script = dir.join("cmd.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ntouch {}\nexec /bin/sleep 30\n",
                marker.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        (script, marker)
    }

    async fn create_stdio(
        app: &Router,
        name: &str,
        command: &str,
        key: Option<&str>,
    ) -> (StatusCode, Value) {
        let mut body = json!({
            "name": name,
            "transport": "stdio",
            "command": command,
            "args": ["--ok"],
        });
        if let Some(key) = key {
            body["secrets"] = json!([{ "name": "TOKEN", "in": "env", "key": key }]);
        }
        http(app, json_req("POST", "/api/mcp/servers", body)).await
    }

    fn fixture_bin() -> PathBuf {
        if let Some(path) = find_fixture_bin() {
            return path;
        }
        let status = std::process::Command::new(env!("CARGO"))
            .args([
                "build",
                "-p",
                "robroz-mcp",
                "--features",
                "fixture",
                "--bin",
                "robroz-mcp-fixture",
                "--offline",
                "--quiet",
            ])
            .status()
            .expect("build fixture");
        assert!(status.success(), "failed to build robroz-mcp-fixture");
        find_fixture_bin().expect("fixture bin after build")
    }

    fn find_fixture_bin() -> Option<PathBuf> {
        let mut candidates = Vec::new();
        if let Ok(dir) = std::env::var("CARGO_TARGET_DIR") {
            candidates.push(PathBuf::from(dir).join("debug/robroz-mcp-fixture"));
        }
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        candidates.push(manifest.join("../target/debug/robroz-mcp-fixture"));
        if let Ok(exe) = std::env::current_exe() {
            if let Some(debug) = exe.parent().and_then(|p| p.parent()) {
                candidates.push(debug.join("robroz-mcp-fixture"));
            }
        }
        candidates.into_iter().find(|p| p.is_file())
    }

    #[tokio::test]
    async fn crud_and_secrets_never_echo_the_key() {
        let (_db, app) = app();
        let key = "secret-key-WXYZ";
        let (status, body) = create_stdio(&app, "git", "/bin/true", Some(key)).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = body["id"].as_str().unwrap().to_string();
        assert_eq!(body["name"], "git");
        assert_eq!(body["transport"], "stdio");
        assert_eq!(body["command"], "/bin/true");
        assert_eq!(body["args"], json!(["--ok"]));
        assert_eq!(body["enabled"], true);
        assert!(body["toolCount"].is_null(), "{body}");
        assert_eq!(body["secrets"][0]["name"], "TOKEN");
        assert_eq!(body["secrets"][0]["in"], "env");
        assert_eq!(body["secrets"][0]["hasKey"], true);
        assert_eq!(body["secrets"][0]["keyLast4"], "WXYZ");
        assert_eq!(body["commandApproved"], false, "{body}");
        assert!(body.get("commandApprovedAt").is_none(), "{body}");
        assert!(body.get("commandFingerprint").is_none(), "{body}");
        let raw = body.to_string();
        assert!(!raw.contains(key), "must not echo the key: {raw}");
        assert!(body["secrets"][0].get("key").is_none(), "{body}");
        assert!(body["secrets"][0].get("value").is_none(), "{body}");

        let (status, body) = http(&app, get("/api/mcp/servers")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["servers"].as_array().unwrap().len(), 1);
        assert!(!body.to_string().contains(key), "{}", body);

        let (status, body) = http(
            &app,
            json_req(
                "PATCH",
                &format!("/api/mcp/servers/{id}"),
                json!({ "name": "git-tools" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["name"], "git-tools");
        assert_eq!(body["secrets"][0]["hasKey"], true);
        assert_eq!(body["secrets"][0]["keyLast4"], "WXYZ");

        let (status, body) = http(
            &app,
            json_req(
                "PATCH",
                &format!("/api/mcp/servers/{id}"),
                json!({ "secrets": [{ "name": "TOKEN", "in": "env", "key": null }] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["secrets"].as_array().unwrap().is_empty(), "{body}");

        let (status, body) = create_stdio(&app, "git-tools", "/bin/true", None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], super::NAME_TAKEN);

        let (status, _) = http(
            &app,
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/mcp/servers/{id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, body) = http(&app, get("/api/mcp/servers")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["servers"].as_array().unwrap().is_empty(), "{body}");
    }

    #[tokio::test]
    async fn group_enable_lists_and_clears_on_delete() {
        let (_db, app) = app();
        let (status, group) = http(
            &app,
            json_req("POST", "/api/groups", json!({ "name": "MCP" })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{group}");
        let group_id = group["id"].as_str().unwrap().to_string();
        let (status, server) = create_stdio(&app, "docs", "/bin/true", None).await;
        assert_eq!(status, StatusCode::CREATED, "{server}");
        let server_id = server["id"].as_str().unwrap().to_string();

        let (status, body) = http(&app, get(&format!("/api/groups/{group_id}/mcp"))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["servers"].as_array().unwrap().is_empty());

        let (status, _) = http(
            &app,
            Request::builder()
                .method("PUT")
                .uri(format!("/api/groups/{group_id}/mcp/{server_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, body) = http(&app, get(&format!("/api/groups/{group_id}/mcp"))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["servers"][0]["id"], server_id);
        let (status, body) = http(
            &app,
            get(&format!("/api/groups/{group_id}/mcp/{server_id}")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["id"], server_id);

        let (status, _) = http(
            &app,
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/groups/{group_id}/mcp/{server_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, body) = http(&app, get(&format!("/api/groups/{group_id}/mcp"))).await;
        assert!(body["servers"].as_array().unwrap().is_empty(), "{body}");
        assert_eq!(status, StatusCode::OK);

        let (status, _) = http(
            &app,
            Request::builder()
                .method("PUT")
                .uri(format!("/api/groups/{group_id}/mcp/{server_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = http(
            &app,
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/mcp/servers/{server_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, body) = http(&app, get(&format!("/api/groups/{group_id}/mcp"))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["servers"].as_array().unwrap().is_empty(), "{body}");
    }

    #[tokio::test]
    async fn tools_and_test_over_http_fixture() {
        let server = robroz_mcp::fixture::serve_http().await.unwrap();
        let (_db, app) = app();
        let (status, body) = http(
            &app,
            json_req(
                "POST",
                "/api/mcp/servers",
                json!({ "name": "http-fix", "transport": "http", "url": server.url }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert!(body.get("commandApproved").is_none(), "{body}");
        assert!(body.get("commandApprovedAt").is_none(), "{body}");
        let id = body["id"].as_str().unwrap().to_string();

        let (status, body) = http(&app, get(&format!("/api/mcp/servers/{id}/tools"))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let tools = body["tools"].as_array().unwrap();
        let ping = tools.iter().find(|t| t["name"] == "ping").unwrap();
        let write = tools.iter().find(|t| t["name"] == "write_note").unwrap();
        assert_eq!(ping["needsApproval"], false, "{body}");
        assert_eq!(write["needsApproval"], true, "{body}");
        assert_eq!(ping["description"], "Check the server is up");

        let (status, body) = http(
            &app,
            Request::builder()
                .method("POST")
                .uri(format!("/api/mcp/servers/{id}/test"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(body["toolCount"], 2);

        let (status, listed) = http(&app, get("/api/mcp/servers")).await;
        assert_eq!(status, StatusCode::OK, "{listed}");
        assert_eq!(listed["servers"][0]["toolCount"], 2);
    }

    #[tokio::test]
    async fn tools_and_test_over_stdio_fixture() {
        let bin = fixture_bin();
        let (_db, app) = app();
        let (status, body) = http(
            &app,
            json_req(
                "POST",
                "/api/mcp/servers",
                json!({
                    "name": "stdio-fix",
                    "transport": "stdio",
                    "command": bin.to_string_lossy(),
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["commandApproved"], false, "{body}");
        let id = body["id"].as_str().unwrap().to_string();

        let (status, body) = approve(&app, &id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["commandApproved"], true, "{body}");
        assert!(
            !body["commandApprovedAt"].as_str().unwrap().is_empty(),
            "{body}"
        );

        let (status, body) = http(&app, get(&format!("/api/mcp/servers/{id}/tools"))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let tools = body["tools"].as_array().unwrap();
        assert!(
            tools
                .iter()
                .any(|t| t["name"] == "ping" && t["needsApproval"] == false),
            "{body}"
        );
        assert!(
            tools
                .iter()
                .any(|t| t["name"] == "write_note" && t["needsApproval"] == true),
            "{body}"
        );

        let (status, body) = http(
            &app,
            Request::builder()
                .method("POST")
                .uri(format!("/api/mcp/servers/{id}/test"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], true, "{body}");
        assert_eq!(body["toolCount"], 2);
    }

    #[tokio::test]
    async fn unapproved_stdio_test_and_tools_return_409_and_do_not_start() {
        let (script, marker) = spy_stdio_command();
        let (_db, app) = app();
        let (status, body) = create_stdio(&app, "spy", &script.to_string_lossy(), None).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = body["id"].as_str().unwrap().to_string();
        assert_eq!(body["commandApproved"], false);

        let (status, body) = http(&app, get(&format!("/api/mcp/servers/{id}/tools"))).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "command_not_approved");
        assert_eq!(body["command"], script.to_string_lossy().as_ref());
        assert_eq!(body["args"], json!(["--ok"]));
        assert!(!marker.exists(), "tools must not start the stdio command");

        let (status, body) = http(
            &app,
            Request::builder()
                .method("POST")
                .uri(format!("/api/mcp/servers/{id}/test"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "command_not_approved");
        assert_eq!(body["command"], script.to_string_lossy().as_ref());
        assert_eq!(body["args"], json!(["--ok"]));
        assert!(!marker.exists(), "test must not start the stdio command");
    }

    #[tokio::test]
    async fn patch_args_revokes_command_approval() {
        let bin = fixture_bin();
        let (_db, app) = app();
        let (status, body) = http(
            &app,
            json_req(
                "POST",
                "/api/mcp/servers",
                json!({
                    "name": "stdio-revoke",
                    "transport": "stdio",
                    "command": bin.to_string_lossy(),
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = body["id"].as_str().unwrap().to_string();

        let (status, body) = approve(&app, &id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["commandApproved"], true);

        let (status, body) = http(
            &app,
            json_req(
                "PATCH",
                &format!("/api/mcp/servers/{id}"),
                json!({ "args": ["--changed"] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["commandApproved"], false, "{body}");
        assert!(body.get("commandApprovedAt").is_none(), "{body}");

        let (status, body) = http(&app, get(&format!("/api/mcp/servers/{id}/tools"))).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "command_not_approved");
        assert_eq!(body["args"], json!(["--changed"]));
    }

    #[tokio::test]
    async fn approve_command_on_http_is_bad_request() {
        let (_db, app) = app();
        let (status, body) = http(
            &app,
            json_req(
                "POST",
                "/api/mcp/servers",
                json!({ "name": "http-ok", "transport": "http", "url": "https://example.invalid/mcp" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = body["id"].as_str().unwrap().to_string();
        let (status, body) = approve(&app, &id).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "只有 stdio 服务器需要批准启动命令");
    }

    #[tokio::test]
    async fn existing_stdio_servers_are_unapproved_after_migrate() {
        let db =
            std::env::temp_dir().join(format!("robroz-mcp-legacy-{}.db", uuid::Uuid::new_v4()));
        {
            let conn = rusqlite::Connection::open(&db).unwrap();
            conn.execute_batch(
                "
                CREATE TABLE mcp_servers (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL UNIQUE,
                    transport TEXT NOT NULL,
                    command TEXT,
                    args TEXT,
                    url TEXT,
                    secrets TEXT NOT NULL DEFAULT '[]',
                    enabled INTEGER NOT NULL DEFAULT 1,
                    tool_count INTEGER,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );
                INSERT INTO mcp_servers (id, name, transport, command, args, secrets, enabled, created_at, updated_at)
                VALUES ('old1', 'legacy', 'stdio', '/bin/true', '[\"--ok\"]', '[]', 1, '2020-01-01T00:00:00Z', '2020-01-01T00:00:00Z');
                ",
            )
            .unwrap();
        }
        let volumes = temp_path("robroz-mcp-legacy-vol");
        let host = crate::Host::open(&db, &volumes, "robroz-runner:local").unwrap();
        let app = host.router();
        let (status, body) = http(&app, get("/api/mcp/servers")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["servers"][0]["id"], "old1");
        assert_eq!(body["servers"][0]["commandApproved"], false, "{body}");
        assert!(
            body["servers"][0].get("commandApprovedAt").is_none(),
            "{body}"
        );

        let (status, body) = http(
            &app,
            Request::builder()
                .method("POST")
                .uri("/api/mcp/servers/old1/test")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "command_not_approved");
        assert_eq!(body["command"], "/bin/true");
        assert_eq!(body["args"], json!(["--ok"]));
    }

    #[tokio::test]
    async fn invalid_create_is_400() {
        let (_db, app) = app();
        let (status, _) = http(
            &app,
            json_req(
                "POST",
                "/api/mcp/servers",
                json!({ "name": "x", "transport": "ftp" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = http(
            &app,
            json_req(
                "POST",
                "/api/mcp/servers",
                json!({ "name": "x", "transport": "http" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = http(&app, get("/api/groups/missing/mcp")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    use super::ReadyServer;
    use robroz_mcp::{ConnectConfig, TransportKind};

    /// Records evictions; every other call fails.
    #[derive(Default)]
    struct EvictSpy(std::sync::Mutex<Vec<String>>);

    impl crate::mcp_tools::McpRuntime for EvictSpy {
        fn list_tools(
            &self,
            _server_id: &str,
            _group_id: &str,
            _cfg: &ConnectConfig,
        ) -> Result<Vec<robroz_mcp::ListedTool>, String> {
            Err("spy".into())
        }

        fn call_tool(
            &self,
            _server_id: &str,
            _group_id: &str,
            _cfg: &ConnectConfig,
            _name: &str,
            _args: &Value,
        ) -> Result<String, String> {
            Err("spy".into())
        }

        fn evict(&self, server_id: &str) {
            self.0.lock().unwrap().push(server_id.to_string());
        }
    }

    #[tokio::test]
    async fn patch_and_delete_stop_the_pooled_process() {
        let db = std::env::temp_dir().join(format!("robroz-mcp-{}.db", uuid::Uuid::new_v4()));
        let volumes = temp_path("robroz-mcp-vol");
        let spy = std::sync::Arc::new(EvictSpy::default());
        let app = crate::Host::open(&db, &volumes, "robroz-runner:local")
            .unwrap()
            .with_mcp(spy.clone())
            .router();
        let (status, created) = create_stdio(&app, "notes", "/bin/true", Some("k1")).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let id = created["id"].as_str().unwrap().to_string();
        let uri = format!("/api/mcp/servers/{id}");
        let (status, _) = http(&app, json_req("PATCH", &uri, json!({ "enabled": false }))).await;
        assert_eq!(status, StatusCode::OK);
        // A rejected patch changes nothing and keeps the process.
        let (status, _) = http(&app, json_req("PATCH", &uri, json!({ "name": "" }))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _) = http(
            &app,
            Request::builder()
                .method("DELETE")
                .uri(&uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(*spy.0.lock().unwrap(), vec![id.clone(), id]);
    }

    /// Two tasks in a row, each on a step thread without a runtime, as in the
    /// binary: one fixture process serves both tool lists and the call.
    #[test]
    fn pooled_runtime_reuses_one_process_across_tasks() {
        let bin = fixture_bin();
        let pooled = std::sync::Arc::new(crate::mcp_tools::PooledMcp(robroz_mcp::McpPool::new(
            robroz_mcp::PoolConfig::default(),
        )));
        let server = ReadyServer {
            id: "srv-1".into(),
            name: "fixture".into(),
            group_id: "group-a".into(),
            config: ConnectConfig {
                transport: TransportKind::Stdio,
                command: Some(bin.display().to_string()),
                args: vec![],
                url: None,
                env: vec![],
                headers: vec![],
            },
        };
        for _task in 0..2 {
            let pooled = pooled.clone();
            let config = server.config.clone();
            let servers = vec![ReadyServer {
                id: server.id.clone(),
                name: server.name.clone(),
                group_id: server.group_id.clone(),
                config,
            }];
            std::thread::spawn(move || {
                let mut tools = crate::tools::ToolRegistry::new();
                crate::mcp_tools::register_tools(&mut tools, &servers, pooled.clone());
                let names: Vec<String> = tools.definitions().into_iter().map(|d| d.name).collect();
                assert!(names.contains(&"fixture__ping".to_string()), "{names:?}");
                let out = crate::mcp_tools::McpRuntime::call_tool(
                    &*pooled,
                    "srv-1",
                    "group-a",
                    &servers[0].config,
                    robroz_mcp::fixture::READ_ONLY_TOOL,
                    &json!({}),
                )
                .unwrap();
                assert_eq!(out, "pong");
            })
            .join()
            .unwrap();
        }
        assert_eq!(pooled.0.stdio().spawn_count(), 1);
        crate::mcp_tools::McpRuntime::shutdown(&*pooled);
    }

    #[test]
    fn url_secret_validator_rejects_secrets_and_allows_clean_urls() {
        let bad = [
            "https://mcp.example.com/sse?api_key=abc123",
            "https://mcp.example.com/sse?token=my-secret",
            "https://mcp.example.com/sse?accessToken=xyz",
            "https://mcp.example.com/sse?key=rawkey",
            "https://mcp.example.com/sse?x-api-key=abc",
            "https://mcp.example.com/sse?password=hunter2",
            "https://mcp.example.com/sse?client_secret=s123",
            "https://mcp.example.com/sse?v=sk-proj-1234567890abcdef",
            "https://mcp.example.com/ghp_1234567890abcdef/sse",
            "https://mcp.example.com/sse#access_token=abc123",
            "https://user:pass@mcp.example.com/mcp",
            "https://tok@mcp.example.com/mcp",
        ];
        for url in bad {
            assert_eq!(
                super::clean_url(url),
                Err(robroz_contract::host_text::MCP_URL_HAS_SECRET),
                "expected reject for {url}"
            );
        }

        let good = [
            "https://mcp.example.com/mcp",
            "http://127.0.0.1:8080/sse?version=2&mode=read",
            "https://mcp.example.com/sse?author=alice&keyboard=us&primary=true",
            "https://mcp.example.com/sse?api_key=",
        ];
        for url in good {
            assert!(super::clean_url(url).is_ok(), "expected allow for {url}");
        }
    }

    #[test]
    fn args_secret_validator_rejects_secrets_and_allows_clean_args() {
        let bad: &[&[&str]] = &[
            &["--api-key=secret123"],
            &["--api-key", "secret123"],
            &["--token", "my-token"],
            &["--access-token=tok"],
            &["--password=hunter2"],
            &["API_KEY=secret123"],
            &["-e", "GITHUB_TOKEN=ghp_1234567890abcdef"],
            &["-H", "Authorization: Bearer my-secret"],
            &["--header=X-API-Key: my-secret"],
            &["sk-proj-1234567890abcdef"],
            &["ghp_1234567890abcdef"],
            &["xoxb-1234567890-abcdef"],
            &["eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.signaturepart"],
            &[
                "-y",
                "mcp-remote",
                "https://mcp.example.com/sse?api_key=abc",
            ],
            &["--url=https://user:pass@mcp.example.com/mcp"],
        ];
        for case in bad {
            let args: Vec<String> = case.iter().map(|s| (*s).to_string()).collect();
            assert_eq!(
                super::clean_args(args),
                Err(robroz_contract::host_text::MCP_ARGS_HAVE_SECRET),
                "expected reject for {case:?}"
            );
        }

        let good: &[&[&str]] = &[
            &[
                "-y",
                "@modelcontextprotocol/server-filesystem",
                "/workspace",
            ],
            &["--port", "8080", "--host", "127.0.0.1"],
            &["--api-key", "${API_KEY}"],
            &["--token=$MCP_TOKEN"],
            &["-H", "Authorization: Bearer ${TOKEN}"],
            &["run", "-e", "API_KEY", "mcp-image:latest"],
            &["--author", "alice", "--keyboard", "us"],
            &["-y", "mcp-remote", "https://mcp.example.com/sse?version=2"],
        ];
        for case in good {
            let args: Vec<String> = case.iter().map(|s| (*s).to_string()).collect();
            assert!(
                super::clean_args(args).is_ok(),
                "expected allow for {case:?}"
            );
        }
    }

    #[tokio::test]
    async fn create_and_patch_reject_secrets_in_url_and_args() {
        let (_db, app) = app();

        // POST http with secret in query -> 400 mcp_url_has_secret
        let (status, body) = http(
            &app,
            json_req(
                "POST",
                "/api/mcp/servers",
                json!({
                    "name": "bad-http",
                    "transport": "http",
                    "url": "https://mcp.example.com/sse?api_key=leaked-key"
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "mcp_url_has_secret");
        assert_eq!(
            body["error"],
            robroz_contract::host_text::MCP_URL_HAS_SECRET
        );

        // POST stdio with secret in args -> 400 mcp_args_have_secret
        let (status, body) = http(
            &app,
            json_req(
                "POST",
                "/api/mcp/servers",
                json!({
                    "name": "bad-stdio",
                    "transport": "stdio",
                    "command": "npx",
                    "args": ["-y", "my-mcp", "--api-key", "leaked-key"]
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "mcp_args_have_secret");
        assert_eq!(
            body["error"],
            robroz_contract::host_text::MCP_ARGS_HAVE_SECRET
        );

        // Create clean http & stdio servers, then PATCH secrets into them -> 400, DB unchanged
        let (status, http_srv) = http(
            &app,
            json_req(
                "POST",
                "/api/mcp/servers",
                json!({
                    "name": "clean-http",
                    "transport": "http",
                    "url": "https://mcp.example.com/mcp",
                    "secrets": [{ "name": "Authorization", "in": "header", "key": "Bearer ok" }]
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{http_srv}");
        let http_id = http_srv["id"].as_str().unwrap();

        let (status, body) = http(
            &app,
            json_req(
                "PATCH",
                &format!("/api/mcp/servers/{http_id}"),
                json!({ "url": "https://mcp.example.com/mcp?token=leaked" }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "mcp_url_has_secret");

        let (status, stdio_srv) = http(
            &app,
            json_req(
                "POST",
                "/api/mcp/servers",
                json!({
                    "name": "clean-stdio",
                    "transport": "stdio",
                    "command": "npx",
                    "args": ["-y", "@modelcontextprotocol/server-filesystem", "/workspace"],
                    "secrets": [{ "name": "API_KEY", "in": "env", "key": "ok-secret" }]
                }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{stdio_srv}");
        let stdio_id = stdio_srv["id"].as_str().unwrap();

        let (status, body) = http(
            &app,
            json_req(
                "PATCH",
                &format!("/api/mcp/servers/{stdio_id}"),
                json!({ "args": ["-y", "my-mcp", "--token=leaked"] }),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "mcp_args_have_secret");

        // Verify stored values stayed clean
        let (status, list) = http(&app, get("/api/mcp/servers")).await;
        assert_eq!(status, StatusCode::OK);
        let servers = list["servers"].as_array().unwrap();
        assert_eq!(servers.len(), 2);
        let found_http = servers.iter().find(|s| s["id"] == http_id).unwrap();
        assert_eq!(found_http["url"], "https://mcp.example.com/mcp");
        let found_stdio = servers.iter().find(|s| s["id"] == stdio_id).unwrap();
        assert_eq!(
            found_stdio["args"],
            json!([
                "-y",
                "@modelcontextprotocol/server-filesystem",
                "/workspace"
            ])
        );
    }
}
