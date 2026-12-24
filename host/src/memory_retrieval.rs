//! Over-budget (>4000 chars) memory retrieval for system prompts.
//!
//! Default mode is local SQLite FTS5 (`ROBROZ_MEMORY_RETRIEVAL=fts5`, free and
//! offline). Optional `vector` and `hybrid` modes call an OpenAI-compatible
//! `{baseUrl}/embeddings` endpoint and cache vectors in `memory_embeddings`
//! keyed by `(memory_id, updated_at, model)`. Any vector/hybrid configuration
//! issue, network failure, non-2xx response, or timeout logs a sanitized
//! warning (never containing any key) and silently falls back to local `fts5`.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::time::Duration;

use robroz_contract::{Memory, MemoryScope};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::memories::{
    conversation_kept, kept_for, profile_kept, profile_prompt_section, prompt_line, prompt_section,
    shared_kept, MEMORY_PROMPT_HEADER, MEMORY_PROMPT_MAX,
};
use crate::pump::Db;

pub const ENV_RETRIEVAL: &str = "ROBROZ_MEMORY_RETRIEVAL";
pub const ENV_EMBED_BASE_URL: &str = "ROBROZ_MEMORY_EMBED_BASE_URL";
pub const ENV_EMBED_MODEL: &str = "ROBROZ_MEMORY_EMBED_MODEL";
pub const ENV_EMBED_KEY: &str = "ROBROZ_MEMORY_EMBED_KEY";
pub const ENV_EMBED_KEY_FILE: &str = "ROBROZ_MEMORY_EMBED_KEY_FILE";
pub const ENV_EMBED_TIMEOUT_MS: &str = "ROBROZ_MEMORY_EMBED_TIMEOUT_MS";

const DEFAULT_TIMEOUT_MS: u64 = 5000;
const RRF_K: f64 = 60.0;

pub(crate) const SCHEMA: &str = "
    CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
        text,
        content='memories',
        content_rowid='rowid',
        tokenize='unicode61'
    );
    CREATE TRIGGER IF NOT EXISTS memories_fts_ai AFTER INSERT ON memories BEGIN
        INSERT INTO memories_fts(rowid, text) VALUES (new.rowid, new.text);
    END;
    CREATE TRIGGER IF NOT EXISTS memories_fts_ad AFTER DELETE ON memories BEGIN
        INSERT INTO memories_fts(memories_fts, rowid, text) VALUES ('delete', old.rowid, old.text);
    END;
    CREATE TRIGGER IF NOT EXISTS memories_fts_au AFTER UPDATE OF text ON memories BEGIN
        INSERT INTO memories_fts(memories_fts, rowid, text) VALUES ('delete', old.rowid, old.text);
        INSERT INTO memories_fts(rowid, text) VALUES (new.rowid, new.text);
    END;
    CREATE TABLE IF NOT EXISTS memory_embeddings (
        memory_id TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        model TEXT NOT NULL,
        embedding BLOB NOT NULL,
        PRIMARY KEY (memory_id, updated_at, model)
    );
    CREATE TRIGGER IF NOT EXISTS memory_embeddings_ad AFTER DELETE ON memories BEGIN
        DELETE FROM memory_embeddings WHERE memory_id = old.id;
    END;
    CREATE TRIGGER IF NOT EXISTS memory_embeddings_au AFTER UPDATE OF updated_at ON memories BEGIN
        DELETE FROM memory_embeddings WHERE memory_id = old.id AND updated_at <> new.updated_at;
    END;
";

/// Ensure `memories_fts`, its sync triggers, and `memory_embeddings` exist, and
/// rebuild `memories_fts` once when the virtual table is first created so
/// pre-existing `memories` rows are indexed immediately.
pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let fts_existed = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'memories_fts'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    conn.execute_batch(SCHEMA)?;
    if !fts_existed {
        conn.execute(
            "INSERT INTO memories_fts(memories_fts) VALUES('rebuild')",
            [],
        )?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetrievalMode {
    Fts5,
    Vector,
    Hybrid,
}

impl RetrievalMode {
    fn parse(raw: Option<&str>) -> Self {
        match raw
            .map(str::trim)
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "vector" => Self::Vector,
            "hybrid" => Self::Hybrid,
            _ => Self::Fts5,
        }
    }
}

#[derive(Clone)]
pub(crate) struct EmbedConfig {
    pub base_url: String,
    pub model: String,
    api_key: Option<String>,
    pub timeout: Duration,
}

impl fmt::Debug for EmbedConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmbedConfig")
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("has_api_key", &self.api_key.is_some())
            .field("timeout", &self.timeout)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RetrievalConfig {
    pub mode: RetrievalMode,
    /// `Ok(Some(cfg))` when vector/hybrid is configured; `Err(reason)` when
    /// vector/hybrid was requested but misconfigured (sanitized, no secrets).
    pub embed: Result<Option<EmbedConfig>, String>,
}

impl RetrievalConfig {
    pub(crate) fn fts5() -> Self {
        Self {
            mode: RetrievalMode::Fts5,
            embed: Ok(None),
        }
    }

    pub(crate) fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub(crate) fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let mode = RetrievalMode::parse(lookup(ENV_RETRIEVAL).as_deref());
        if mode == RetrievalMode::Fts5 {
            return Self::fts5();
        }
        let embed = parse_embed_config(&lookup);
        Self {
            mode,
            embed: embed.map(Some),
        }
    }
}

fn non_empty(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn parse_timeout(raw: Option<String>) -> Duration {
    let ms = raw
        .as_deref()
        .map(str::trim)
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_TIMEOUT_MS);
    Duration::from_millis(ms)
}

fn read_key_pair<F>(lookup: &F, key_var: &str, file_var: &str) -> Result<Option<String>, String>
where
    F: Fn(&str) -> Option<String>,
{
    let raw_key = non_empty(lookup(key_var));
    let raw_file = non_empty(lookup(file_var));
    if raw_key.is_some() && raw_file.is_some() {
        return Err(format!("{key_var} and {file_var} cannot both be set"));
    }
    let key = match (raw_key, raw_file) {
        (Some(k), None) => Some(k),
        (None, Some(path)) => {
            let contents =
                std::fs::read_to_string(&path).map_err(|_| format!("failed to read {file_var}"))?;
            let trimmed = contents.trim().to_string();
            if trimmed.is_empty() {
                return Err(format!("{file_var} is empty"));
            }
            Some(trimmed)
        }
        _ => None,
    };
    if let Some(ref k) = key {
        if k.chars().any(char::is_whitespace) {
            return Err(format!("{key_var} must not contain whitespace"));
        }
    }
    Ok(key)
}

fn parse_embed_config<F>(lookup: &F) -> Result<EmbedConfig, String>
where
    F: Fn(&str) -> Option<String>,
{
    let model = non_empty(lookup(ENV_EMBED_MODEL))
        .ok_or_else(|| format!("{ENV_EMBED_MODEL} is not set"))?;

    let raw_url = non_empty(lookup(ENV_EMBED_BASE_URL))
        .or_else(|| non_empty(lookup(robroz_model::ENV_BASE_URL)))
        .ok_or_else(|| format!("{ENV_EMBED_BASE_URL} (or ROBROZ_MODEL_BASE_URL) is not set"))?;
    if !raw_url.starts_with("http://") && !raw_url.starts_with("https://") {
        return Err(format!(
            "{ENV_EMBED_BASE_URL} must start with http:// or https://"
        ));
    }
    let base_url = raw_url.trim_end_matches('/').to_string();

    let api_key = match read_key_pair(lookup, ENV_EMBED_KEY, ENV_EMBED_KEY_FILE)? {
        Some(k) => Some(k),
        None => read_key_pair(lookup, robroz_model::ENV_KEY, robroz_model::ENV_KEY_FILE)?,
    };

    let timeout = parse_timeout(lookup(ENV_EMBED_TIMEOUT_MS));
    Ok(EmbedConfig {
        base_url,
        model,
        api_key,
        timeout,
    })
}

/// Build the full memory prompt block (`About the user:` + `You remember:`) for
/// a task, releasing the SQLite mutex before any optional embedding HTTP call.
#[cfg(test)]
pub(crate) fn prompt_sections_for_task(
    db: &impl Db,
    bot_id: &str,
    task_prompt: &str,
    cfg: &RetrievalConfig,
) -> rusqlite::Result<Option<String>> {
    prompt_sections_for_task_in_group(db, bot_id, None, task_prompt, cfg)
}

/// Like [`prompt_sections_for_task`], also including conversation-scoped
/// memories (`conv:<group_id>`) strictly isolated to `group_id`.
pub(crate) fn prompt_sections_for_task_in_group(
    db: &impl Db,
    bot_id: &str,
    group_id: Option<&str>,
    task_prompt: &str,
    cfg: &RetrievalConfig,
) -> rusqlite::Result<Option<String>> {
    let (profile_sec, remembered) = db.with(|conn| -> rusqlite::Result<_> {
        let profile = profile_prompt_section(&profile_kept(conn)?);
        let mut remembered = Vec::new();
        if let Some(gid) = group_id {
            remembered.extend(conversation_kept(conn, gid)?);
        }
        remembered.extend(kept_for(conn, bot_id)?);
        remembered.extend(shared_kept(conn)?);
        Ok((profile, remembered))
    })?;

    let remembered_sec = if remembered.is_empty() {
        None
    } else if fits_entirely(&remembered, MEMORY_PROMPT_MAX) {
        prompt_section(&remembered)
    } else {
        select_over_budget(
            db,
            bot_id,
            group_id,
            task_prompt,
            &remembered,
            cfg,
            MEMORY_PROMPT_MAX,
        )?
    };

    let parts: Vec<String> = [profile_sec, remembered_sec]
        .into_iter()
        .flatten()
        .collect();
    Ok(if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    })
}

fn fits_entirely(memories: &[Memory], max_chars: usize) -> bool {
    let mut total = MEMORY_PROMPT_HEADER.chars().count();
    for m in memories {
        total += 1 + prompt_line(m).chars().count();
        if total > max_chars {
            return false;
        }
    }
    true
}

fn select_over_budget(
    db: &impl Db,
    bot_id: &str,
    group_id: Option<&str>,
    task_prompt: &str,
    remembered: &[Memory],
    cfg: &RetrievalConfig,
    max_chars: usize,
) -> rusqlite::Result<Option<String>> {
    let fts_ids = db.with(|conn| fts5_rank_ids_in_group(conn, bot_id, group_id, task_prompt))?;
    if cfg.mode == RetrievalMode::Fts5 {
        return Ok(assemble_budgeted(remembered, &fts_ids, max_chars));
    }

    let embed_cfg = match &cfg.embed {
        Ok(Some(c)) => c,
        Ok(None) => return Ok(assemble_budgeted(remembered, &fts_ids, max_chars)),
        Err(reason) => {
            eprintln!("memories: vector retrieval config invalid ({reason}); falling back to fts5");
            return Ok(assemble_budgeted(remembered, &fts_ids, max_chars));
        }
    };

    match vector_rank_ids(db, bot_id, task_prompt, remembered, embed_cfg) {
        Ok(vec_ids) => {
            let ranked = match cfg.mode {
                RetrievalMode::Vector => vec_ids,
                RetrievalMode::Hybrid => rrf_merge(remembered, bot_id, &fts_ids, &vec_ids),
                RetrievalMode::Fts5 => fts_ids,
            };
            Ok(assemble_budgeted(remembered, &ranked, max_chars))
        }
        Err(err) => {
            eprintln!("memories: embedding retrieval failed ({err}); falling back to fts5");
            Ok(assemble_budgeted(remembered, &fts_ids, max_chars))
        }
    }
}

/// Fill up to `max_chars` with whole entries in `ranked_ids` order (skipping
/// any single entry that does not fit), then backfill remaining room with
/// unselected entries in `remembered` order (`bot:<id>` newest-first, then
/// `shared` newest-first).
pub(crate) fn assemble_budgeted(
    remembered: &[Memory],
    ranked_ids: &[String],
    max_chars: usize,
) -> Option<String> {
    let by_id: HashMap<&str, &Memory> = remembered.iter().map(|m| (m.id.as_str(), m)).collect();
    let mut selected: HashSet<String> = HashSet::new();
    let mut lines: Vec<String> = Vec::new();
    let mut total = MEMORY_PROMPT_HEADER.chars().count();

    let mut try_add = |m: &Memory| {
        if selected.contains(&m.id) {
            return;
        }
        let line = prompt_line(m);
        let cost = 1 + line.chars().count();
        if total + cost <= max_chars {
            total += cost;
            selected.insert(m.id.clone());
            lines.push(line);
        }
    };

    for id in ranked_ids {
        if let Some(m) = by_id.get(id.as_str()) {
            try_add(m);
        }
    }
    for m in remembered {
        try_add(m);
    }

    if lines.is_empty() {
        return None;
    }
    Some(format!("{MEMORY_PROMPT_HEADER}\n{}", lines.join("\n")))
}

/// Build a safe FTS5 MATCH query from arbitrary user prompt text.
/// Strips FTS5 operators/punctuation and quotes each term, joined by `OR`.
pub(crate) fn build_fts5_query(prompt: &str) -> Option<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in prompt.split(|c: char| !c.is_alphanumeric() && c != '_') {
        let tok = raw.trim();
        if tok.is_empty() {
            continue;
        }
        let lower = tok.to_ascii_lowercase();
        if matches!(lower.as_str(), "and" | "or" | "not" | "near") {
            continue;
        }
        if seen.insert(lower) {
            let escaped = tok.replace('"', "\"\"");
            tokens.push(format!("\"{escaped}\""));
            if tokens.len() >= 32 {
                break;
            }
        }
    }
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" OR "))
    }
}

/// Query `memories_fts` for `bot:<bot_id>` and `shared` kept memories, ordered
/// by BM25 relevance, tie-broken by own scope before `shared`, then newest
/// `updated_at` / `rowid`.
#[cfg(test)]
pub(crate) fn fts5_rank_ids(
    conn: &Connection,
    bot_id: &str,
    task_prompt: &str,
) -> rusqlite::Result<Vec<String>> {
    fts5_rank_ids_in_group(conn, bot_id, None, task_prompt)
}

pub(crate) fn fts5_rank_ids_in_group(
    conn: &Connection,
    bot_id: &str,
    group_id: Option<&str>,
    task_prompt: &str,
) -> rusqlite::Result<Vec<String>> {
    let Some(query) = build_fts5_query(task_prompt) else {
        return Ok(Vec::new());
    };
    let own = MemoryScope::for_bot(bot_id).to_string();
    let shared = MemoryScope::Shared.to_string();
    if let Some(gid) = group_id {
        let conv = MemoryScope::for_conversation(gid).to_string();
        let mut stmt = conn.prepare(
            "SELECT m.id
             FROM memories_fts
             JOIN memories m ON m.rowid = memories_fts.rowid
             WHERE memories_fts MATCH ?1
               AND m.scope IN (?2, ?3, ?4)
               AND m.status = 'kept'
               AND m.forgotten_at IS NULL
             ORDER BY bm25(memories_fts) ASC, (m.scope = ?4) DESC, (m.scope = ?2) DESC, m.updated_at DESC, m.rowid DESC",
        )?;
        let rows = stmt.query_map(params![query, own, shared, conv], |r| r.get::<_, String>(0))?;
        return rows.collect();
    }
    let mut stmt = conn.prepare(
        "SELECT m.id
         FROM memories_fts
         JOIN memories m ON m.rowid = memories_fts.rowid
         WHERE memories_fts MATCH ?1
           AND m.scope IN (?2, ?3)
           AND m.status = 'kept'
           AND m.forgotten_at IS NULL
         ORDER BY bm25(memories_fts) ASC, (m.scope = ?2) DESC, m.updated_at DESC, m.rowid DESC",
    )?;
    let rows = stmt.query_map(params![query, own, shared], |r| r.get::<_, String>(0))?;
    rows.collect()
}

/// Combine FTS5 and vector rankings via Reciprocal Rank Fusion (RRF, k=60).
/// Tie-break: own scope before `shared`, then original `remembered` order
/// (newest `updated_at` first).
pub(crate) fn rrf_merge(
    remembered: &[Memory],
    bot_id: &str,
    fts_ids: &[String],
    vec_ids: &[String],
) -> Vec<String> {
    let own = MemoryScope::for_bot(bot_id).to_string();
    let mut scores: HashMap<&str, f64> = HashMap::new();
    for (idx, id) in fts_ids.iter().enumerate() {
        *scores.entry(id.as_str()).or_insert(0.0) += 1.0 / (RRF_K + (idx as f64) + 1.0);
    }
    for (idx, id) in vec_ids.iter().enumerate() {
        *scores.entry(id.as_str()).or_insert(0.0) += 1.0 / (RRF_K + (idx as f64) + 1.0);
    }
    let order: HashMap<&str, (bool, usize)> = remembered
        .iter()
        .enumerate()
        .map(|(i, m)| (m.id.as_str(), (m.scope == own, i)))
        .collect();
    let mut ids: Vec<String> = scores.keys().map(|s| (*s).to_string()).collect();
    ids.sort_by(|a, b| {
        let sa = scores.get(a.as_str()).copied().unwrap_or(0.0);
        let sb = scores.get(b.as_str()).copied().unwrap_or(0.0);
        sb.total_cmp(&sa).then_with(|| {
            let (own_a, idx_a) = order
                .get(a.as_str())
                .copied()
                .unwrap_or((false, usize::MAX));
            let (own_b, idx_b) = order
                .get(b.as_str())
                .copied()
                .unwrap_or((false, usize::MAX));
            own_b.cmp(&own_a).then_with(|| idx_a.cmp(&idx_b))
        })
    });
    ids
}

fn encode_embedding(vec: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vec.len() * 4);
    for &v in vec {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

fn decode_embedding(bytes: &[u8]) -> Option<Vec<f32>> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let (chunks, _) = bytes.as_chunks::<4>();
    Some(chunks.iter().map(|&c| f32::from_le_bytes(c)).collect())
}

fn cosine_similarity(a: &[f32], b: &[f32]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let xf = f64::from(x);
        let yf = f64::from(y);
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    let denom = na.sqrt() * nb.sqrt();
    if denom == 0.0 || !denom.is_finite() {
        0.0
    } else {
        dot / denom
    }
}

#[derive(Serialize)]
struct EmbedRequest<'a> {
    model: &'a str,
    input: Vec<&'a str>,
}

#[derive(Deserialize)]
struct EmbedResponse {
    data: Vec<EmbedItem>,
}

#[derive(Deserialize)]
struct EmbedItem {
    index: usize,
    embedding: Vec<f32>,
}

fn fetch_embeddings(cfg: &EmbedConfig, inputs: &[&str]) -> Result<Vec<Vec<f32>>, String> {
    if inputs.is_empty() {
        return Ok(Vec::new());
    }
    let url = format!("{}/embeddings", cfg.base_url);
    let body = serde_json::to_string(&EmbedRequest {
        model: &cfg.model,
        input: inputs.to_vec(),
    })
    .map_err(|_| "failed to serialize embeddings request".to_string())?;

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(cfg.timeout))
        .http_status_as_error(false)
        .build()
        .into();

    let mut req = agent.post(&url).header("Content-Type", "application/json");
    if let Some(ref key) = cfg.api_key {
        req = req.header("Authorization", &format!("Bearer {key}"));
    }

    let mut resp = req.send(body.as_bytes()).map_err(|e| {
        format!(
            "transport error: {}",
            sanitize_error(&e.to_string(), cfg.api_key.as_deref())
        )
    })?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(format!("upstream HTTP {status}"));
    }
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|_| "failed to read embeddings response".to_string())?;
    let parsed: EmbedResponse =
        serde_json::from_str(&text).map_err(|_| "invalid embeddings JSON response".to_string())?;
    if parsed.data.len() != inputs.len() {
        return Err(format!(
            "embeddings count mismatch: expected {}, got {}",
            inputs.len(),
            parsed.data.len()
        ));
    }
    let mut out = vec![Vec::new(); inputs.len()];
    for item in parsed.data {
        if item.index >= inputs.len() || item.embedding.is_empty() {
            return Err("invalid embedding index or empty vector".to_string());
        }
        out[item.index] = item.embedding;
    }
    Ok(out)
}

fn sanitize_error(msg: &str, key: Option<&str>) -> String {
    match key {
        Some(k) if !k.is_empty() => msg.replace(k, "[REDACTED]"),
        _ => msg.to_string(),
    }
}

fn vector_rank_ids(
    db: &impl Db,
    bot_id: &str,
    task_prompt: &str,
    remembered: &[Memory],
    cfg: &EmbedConfig,
) -> Result<Vec<String>, String> {
    let query_text = task_prompt.trim();
    if query_text.is_empty() {
        return Ok(Vec::new());
    }

    // 1. Load cached embeddings under lock.
    let mut cached: HashMap<String, Vec<f32>> = db
        .with(|conn| -> rusqlite::Result<_> {
            let mut map = HashMap::new();
            let mut stmt = conn.prepare(
                "SELECT embedding FROM memory_embeddings
                 WHERE memory_id = ?1 AND updated_at = ?2 AND model = ?3",
            )?;
            for m in remembered {
                let blob: Option<Vec<u8>> = stmt
                    .query_row(params![m.id, m.updated_at, cfg.model], |r| {
                        r.get::<_, Vec<u8>>(0)
                    })
                    .optional()?;
                if let Some(blob) = blob {
                    if let Some(v) = decode_embedding(&blob) {
                        map.insert(m.id.clone(), v);
                    }
                }
            }
            Ok(map)
        })
        .map_err(|_| "failed to read memory_embeddings cache".to_string())?;

    // 2. Embed query + missing memories OUTSIDE the DB lock.
    let missing: Vec<&Memory> = remembered
        .iter()
        .filter(|m| !cached.contains_key(&m.id))
        .collect();
    let mut inputs: Vec<&str> = Vec::with_capacity(1 + missing.len());
    inputs.push(query_text);
    for m in &missing {
        inputs.push(&m.text);
    }
    let mut vecs = fetch_embeddings(cfg, &inputs)?;
    let query_vec = vecs.remove(0);

    // 3. Persist newly computed embeddings to SQLite cache.
    if !missing.is_empty() {
        let to_store: Vec<(&str, &str, Vec<u8>)> = missing
            .iter()
            .zip(vecs.iter())
            .map(|(m, v)| (m.id.as_str(), m.updated_at.as_str(), encode_embedding(v)))
            .collect();
        let _ = db.with(|conn| -> rusqlite::Result<_> {
            let tx = conn.unchecked_transaction()?;
            for (id, updated_at, blob) in &to_store {
                tx.execute(
                    "INSERT OR REPLACE INTO memory_embeddings (memory_id, updated_at, model, embedding)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![id, updated_at, cfg.model, blob],
                )?;
            }
            tx.commit()
        });
        for (m, v) in missing.into_iter().zip(vecs) {
            cached.insert(m.id.clone(), v);
        }
    }

    // 4. Rank by cosine similarity, tie-breaking own scope before shared, then recency.
    let own = MemoryScope::for_bot(bot_id).to_string();
    let mut scored: Vec<(f64, bool, usize, String)> = remembered
        .iter()
        .enumerate()
        .filter_map(|(idx, m)| {
            let v = cached.get(&m.id)?;
            let sim = cosine_similarity(&query_vec, v);
            Some((sim, m.scope == own, idx, m.id.clone()))
        })
        .collect();
    scored.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    Ok(scored.into_iter().map(|(_, _, _, id)| id).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn open_test_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::memories::SCHEMA).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS approvals (
                id TEXT PRIMARY KEY,
                subject_kind TEXT,
                subject_id TEXT,
                bot_id TEXT,
                task_id TEXT,
                decision TEXT,
                created_at TEXT
            );
            CREATE TABLE IF NOT EXISTS bots (id TEXT PRIMARY KEY);",
        )
        .unwrap();
        crate::memories::migrate(&conn).unwrap();
        conn
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_mem(
        conn: &Connection,
        id: &str,
        scope: &str,
        kind: &str,
        text: &str,
        status: &str,
        updated_at: &str,
        forgotten_at: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO memories (id, scope, kind, text, source, status, created_at, updated_at, forgotten_at)
             VALUES (?1, ?2, ?3, ?4, 'user', ?5, ?6, ?6, ?7)",
            params![id, scope, kind, text, status, updated_at, forgotten_at],
        )
        .unwrap();
    }

    #[test]
    fn fts5_query_sanitizes_operators_and_punctuation() {
        let q = build_fts5_query("fix \"stripe\" AND (webhook*) OR NOT foo:bar").unwrap();
        assert!(q.contains("\"fix\""));
        assert!(q.contains("\"stripe\""));
        assert!(q.contains("\"webhook\""));
        assert!(q.contains("\"foo\""));
        assert!(q.contains("\"bar\""));
        assert!(!q.contains("\"AND\""));
        assert!(!q.contains("\"NOT\""));
        assert_eq!(build_fts5_query("   *** --- ???  "), None);
    }

    #[test]
    fn fts5_selects_relevant_entries_when_over_budget_and_isolates_scopes() {
        let db = open_test_db();
        let filler = "x".repeat(1200);
        db.with(|conn| -> rusqlite::Result<_> {
            insert_mem(
                conn,
                "prof",
                "user",
                "profile",
                "Panda in London",
                "kept",
                "2026-01-01T00:00:00Z",
                None,
            );
            // Old relevant own memory
            insert_mem(
                conn,
                "ada-stripe",
                "bot:ada",
                "project",
                "Stripe billing webhook retries use idempotency keys",
                "kept",
                "2026-01-01T00:00:01Z",
                None,
            );
            // Relevant shared memory
            insert_mem(
                conn,
                "shared-stripe",
                "shared",
                "habit",
                "Stripe invoices go to finance",
                "kept",
                "2026-01-01T00:00:02Z",
                None,
            );
            // Another bro's memory with same keyword (MUST NOT leak)
            insert_mem(
                conn,
                "bob-stripe",
                "bot:bob",
                "project",
                "Bob private Stripe secret note",
                "kept",
                "2026-01-01T00:00:03Z",
                None,
            );
            // Pending / forgotten memories with same keyword (MUST NOT appear)
            insert_mem(
                conn,
                "ada-pending",
                "bot:ada",
                "project",
                "Pending Stripe note",
                "pending",
                "2026-01-01T00:00:04Z",
                None,
            );
            insert_mem(
                conn,
                "ada-gone",
                "bot:ada",
                "project",
                "Forgotten Stripe note",
                "kept",
                "2026-01-01T00:00:05Z",
                Some("2026-01-02T00:00:00Z"),
            );
            // 4 newer large unrelated fillers pushing total well over 4000 chars
            for i in 1..=4 {
                insert_mem(
                    conn,
                    &format!("filler-{i}"),
                    "bot:ada",
                    "habit",
                    &format!("unrelated filler {i} {filler}"),
                    "kept",
                    &format!("2026-02-0{i}T00:00:00Z"),
                    None,
                );
            }
            Ok(())
        })
        .unwrap();

        let section = prompt_sections_for_task(
            &db,
            "ada",
            "Please audit the Stripe webhook retries",
            &RetrievalConfig::fts5(),
        )
        .unwrap()
        .unwrap();

        assert!(section.starts_with("About the user:\n[profile] Panda in London"));
        let remembered = section.split("\n\n").nth(1).unwrap();
        assert!(remembered.chars().count() <= MEMORY_PROMPT_MAX);
        // Relevant old own + shared memories beat newer unrelated fillers
        assert!(remembered.contains("Stripe billing webhook retries"));
        assert!(remembered.contains("Stripe invoices go to finance"));
        // Own relevant memory comes before shared relevant memory
        let pos_own = remembered.find("Stripe billing webhook retries").unwrap();
        let pos_shared = remembered.find("Stripe invoices go to finance").unwrap();
        assert!(pos_own < pos_shared);
        // Backfills newest unrelated fillers into remaining budget
        assert!(remembered.contains("unrelated filler 4"));
        // Never leaks other bro, pending, or forgotten memories
        assert!(!remembered.contains("Bob private"));
        assert!(!remembered.contains("Pending Stripe"));
        assert!(!remembered.contains("Forgotten Stripe"));
    }

    #[test]
    fn fts5_syncs_updates_and_preexisting_rows_on_migrate() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::memories::SCHEMA).unwrap();
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS approvals (
                id TEXT PRIMARY KEY, subject_kind TEXT, subject_id TEXT,
                bot_id TEXT, task_id TEXT, decision TEXT, created_at TEXT
            );
            CREATE TABLE IF NOT EXISTS bots (id TEXT PRIMARY KEY);",
        )
        .unwrap();
        // Insert BEFORE migrate runs
        insert_mem(
            &conn,
            "m1",
            "bot:ada",
            "habit",
            "legacy kubernetes cluster",
            "kept",
            "2026-01-01T00:00:00Z",
            None,
        );
        crate::memories::migrate(&conn).unwrap();

        let hits = fts5_rank_ids(&conn, "ada", "kubernetes").unwrap();
        assert_eq!(hits, vec!["m1".to_string()]);

        // Update text and verify trigger updates FTS index
        conn.execute(
            "UPDATE memories SET text = 'new nomad cluster' WHERE id = 'm1'",
            [],
        )
        .unwrap();
        assert!(fts5_rank_ids(&conn, "ada", "kubernetes")
            .unwrap()
            .is_empty());
        assert_eq!(
            fts5_rank_ids(&conn, "ada", "nomad").unwrap(),
            vec!["m1".to_string()]
        );
    }

    #[test]
    fn config_parsing_defaults_and_key_redaction() {
        // Default -> fts5
        let cfg = RetrievalConfig::from_lookup(|_| None);
        assert_eq!(cfg.mode, RetrievalMode::Fts5);

        // Unknown -> fts5
        let cfg = RetrievalConfig::from_lookup(|k| match k {
            ENV_RETRIEVAL => Some("bogus".into()),
            _ => None,
        });
        assert_eq!(cfg.mode, RetrievalMode::Fts5);

        // Case-insensitive hybrid + fallback to ROBROZ_MODEL_BASE_URL + bad timeout -> 5000ms
        let cfg = RetrievalConfig::from_lookup(|k| match k {
            ENV_RETRIEVAL => Some("HyBrId".into()),
            ENV_EMBED_MODEL => Some("text-embedding-3-small".into()),
            robroz_model::ENV_BASE_URL => Some("https://api.example.com/v1/".into()),
            ENV_EMBED_KEY => Some("super-secret-embed-key".into()),
            ENV_EMBED_TIMEOUT_MS => Some("0".into()),
            _ => None,
        });
        assert_eq!(cfg.mode, RetrievalMode::Hybrid);
        let embed = cfg.embed.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(embed.base_url, "https://api.example.com/v1");
        assert_eq!(embed.model, "text-embedding-3-small");
        assert_eq!(embed.timeout, Duration::from_millis(5000));
        assert!(!format!("{embed:?}").contains("super-secret-embed-key"));

        // Both KEY and KEY_FILE set -> Err (triggers fallback to fts5)
        let cfg = RetrievalConfig::from_lookup(|k| match k {
            ENV_RETRIEVAL => Some("vector".into()),
            ENV_EMBED_MODEL => Some("m".into()),
            ENV_EMBED_BASE_URL => Some("https://api.example.com/v1".into()),
            ENV_EMBED_KEY => Some("k".into()),
            ENV_EMBED_KEY_FILE => Some("/tmp/does-not-exist".into()),
            _ => None,
        });
        assert!(cfg.embed.is_err());
    }

    fn spawn_mock_embed_server(status: u16, hits: Arc<AtomicUsize>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut raw = Vec::new();
                let mut tmp = [0u8; 8192];
                let header_end = loop {
                    let n = stream.read(&mut tmp).unwrap_or(0);
                    if n == 0 {
                        break raw.len();
                    }
                    raw.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&raw[..header_end]).to_string();
                let content_len: usize = headers
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while raw.len() < header_end + content_len {
                    let n = stream.read(&mut tmp).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&tmp[..n]);
                }
                let body_str = String::from_utf8_lossy(&raw[header_end..]);
                hits.fetch_add(1, Ordering::SeqCst);
                if status != 200 {
                    let resp = format!("HTTP/1.1 {status} Error\r\nContent-Length: 5\r\nConnection: close\r\n\r\nerror");
                    let _ = stream.write_all(resp.as_bytes());
                    continue;
                }
                let val: serde_json::Value = serde_json::from_str(&body_str).unwrap_or_default();
                let inputs = val["input"].as_array().cloned().unwrap_or_default();
                let data: Vec<serde_json::Value> = inputs
                    .iter()
                    .enumerate()
                    .map(|(i, s)| {
                        let txt = s.as_str().unwrap_or("").to_lowercase();
                        // Simple 2D semantic vector: dim0 = payment/billing, dim1 = cooking
                        let vec = if txt.contains("invoice") || txt.contains("payment") {
                            vec![1.0, 0.0]
                        } else {
                            vec![0.0, 1.0]
                        };
                        serde_json::json!({ "index": i, "embedding": vec })
                    })
                    .collect();
                let out = serde_json::json!({ "data": data }).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    out.len(),
                    out
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        format!("http://{addr}/v1")
    }

    #[test]
    fn vector_mode_ranks_by_cosine_caches_embeddings_and_falls_back_on_error() {
        let db = open_test_db();
        let filler = "y".repeat(1200);
        db.with(|conn| -> rusqlite::Result<_> {
            // Semantically related ("invoice") without sharing exact word "payment"
            insert_mem(
                conn,
                "m-inv",
                "bot:ada",
                "project",
                "Quarterly invoice settlement workflow",
                "kept",
                "2026-01-01T00:00:01Z",
                None,
            );
            for i in 1..=4 {
                insert_mem(
                    conn,
                    &format!("m-cook-{i}"),
                    "bot:ada",
                    "habit",
                    &format!("cooking recipe {i} {filler}"),
                    "kept",
                    &format!("2026-02-0{i}T00:00:00Z"),
                    None,
                );
            }
            Ok(())
        })
        .unwrap();

        let hits = Arc::new(AtomicUsize::new(0));
        let base_url = spawn_mock_embed_server(200, Arc::clone(&hits));
        let cfg = RetrievalConfig {
            mode: RetrievalMode::Vector,
            embed: Ok(Some(EmbedConfig {
                base_url,
                model: "mock-embed".into(),
                api_key: None,
                timeout: Duration::from_secs(2),
            })),
        };

        let sec1 = prompt_sections_for_task(&db, "ada", "payment question", &cfg)
            .unwrap()
            .unwrap();
        assert!(sec1.contains("Quarterly invoice settlement workflow"));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Cache holds all 5 memories
        let cached_count: i64 = db
            .with(|conn| conn.query_row("SELECT COUNT(*) FROM memory_embeddings", [], |r| r.get(0)))
            .unwrap();
        assert_eq!(cached_count, 5);

        // Hybrid mode also picks invoice via RRF and reuses cache
        let hybrid_cfg = RetrievalConfig {
            mode: RetrievalMode::Hybrid,
            embed: cfg.embed.clone(),
        };
        let sec_hybrid = prompt_sections_for_task(&db, "ada", "payment question", &hybrid_cfg)
            .unwrap()
            .unwrap();
        assert!(sec_hybrid.contains("Quarterly invoice settlement workflow"));

        // Updating updated_at invalidates stale embedding via trigger
        db.execute(
            "UPDATE memories SET updated_at = '2026-03-01T00:00:00Z' WHERE id = 'm-inv'",
            [],
        )
        .unwrap();
        let remaining: i64 = db
            .with(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM memory_embeddings WHERE memory_id = 'm-inv'",
                    [],
                    |r| r.get(0),
                )
            })
            .unwrap();
        assert_eq!(remaining, 0);

        // Upstream 500 error silently falls back to fts5 without failing
        let err_hits = Arc::new(AtomicUsize::new(0));
        let bad_url = spawn_mock_embed_server(500, Arc::clone(&err_hits));
        let bad_cfg = RetrievalConfig {
            mode: RetrievalMode::Hybrid,
            embed: Ok(Some(EmbedConfig {
                base_url: bad_url,
                model: "mock-embed".into(),
                api_key: Some("secret-never-logged".into()),
                timeout: Duration::from_secs(2),
            })),
        };
        let sec_fallback = prompt_sections_for_task(&db, "ada", "invoice", &bad_cfg)
            .unwrap()
            .unwrap();
        assert!(sec_fallback.contains("Quarterly invoice settlement workflow"));
        assert_eq!(err_hits.load(Ordering::SeqCst), 1);
    }
}
