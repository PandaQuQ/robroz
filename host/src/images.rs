//! Wave 2 P1-2: Grouped image attachments (`contract-v0.4.5`).
//!
//! - `POST /api/groups/{id}/attachments/images` (group-member only): accepts
//!   either `multipart/form-data` (field `file`, optional `alt`) or a raw
//!   image body with an allowed `Content-Type` (optional `?alt=`). Verifies
//!   magic bytes (PNG/JPEG/WebP/GIF), size <= 10 MiB, optional alt <= 200
//!   chars, computes lowercase hex SHA-256, and stores bytes scoped to the
//!   group.
//! - `GET /api/groups/{id}/attachments/images/{attachmentId}` (group-member
//!   only): streams raw image bytes with `Content-Type`,
//!   `X-Content-Type-Options: nosniff`, and `Cache-Control: private, max-age=86400`.

use std::collections::HashMap;

use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use robroz_contract::{
    host_text, is_allowed_image_mime, ImageAttachment, IMAGE_ATTACHMENTS_PER_MESSAGE_MAX,
    IMAGE_ATTACHMENT_ALT_MAX, IMAGE_ATTACHMENT_MAX_BYTES,
};
use rusqlite::{params, Connection, OptionalExtension};

use crate::extract::{Json, Path as AxumPath};
use crate::{db_error, error_response, groups, lock_db, new_id, now_rfc3339, AppState};

/// Max raw HTTP body accepted on the upload endpoint (image cap + 1 MiB multipart framing).
pub(crate) const UPLOAD_BODY_LIMIT: usize = IMAGE_ATTACHMENT_MAX_BYTES + 1024 * 1024;

pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS image_attachments (
            id TEXT PRIMARY KEY,
            group_id TEXT NOT NULL,
            uploader_user_id TEXT NOT NULL,
            mime TEXT NOT NULL,
            size_bytes INTEGER NOT NULL,
            width INTEGER,
            height INTEGER,
            alt TEXT,
            sha256 TEXT NOT NULL,
            data BLOB NOT NULL,
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_image_attachments_group
            ON image_attachments (group_id);
        CREATE TABLE IF NOT EXISTS message_images (
            message_id TEXT NOT NULL,
            attachment_id TEXT NOT NULL,
            position INTEGER NOT NULL,
            PRIMARY KEY (message_id, position)
        );
        CREATE INDEX IF NOT EXISTS idx_message_images_message
            ON message_images (message_id);
        CREATE INDEX IF NOT EXISTS idx_message_images_attachment
            ON message_images (attachment_id);",
    )
}

pub(crate) enum ImageSayError {
    TooManyImages,
    NotFound,
}

/// Validate `image_ids` for `POST /api/groups/{id}/say` and load their metadata in order.
pub(crate) fn validate_and_load_for_say(
    conn: &Connection,
    group_id: &str,
    image_ids: &[String],
) -> rusqlite::Result<Result<Vec<ImageAttachment>, ImageSayError>> {
    if image_ids.len() > IMAGE_ATTACHMENTS_PER_MESSAGE_MAX {
        return Ok(Err(ImageSayError::TooManyImages));
    }
    let mut out = Vec::with_capacity(image_ids.len());
    let mut stmt = conn.prepare(
        "SELECT id, mime, size_bytes, width, height, alt, sha256
         FROM image_attachments
         WHERE id = ?1 AND group_id = ?2",
    )?;
    for raw_id in image_ids {
        let id = raw_id.trim();
        let row = stmt
            .query_row(params![id, group_id], |r| {
                let id: String = r.get(0)?;
                let size_bytes: i64 = r.get(2)?;
                let width: Option<i64> = r.get(3)?;
                let height: Option<i64> = r.get(4)?;
                Ok(ImageAttachment {
                    url: attachment_url(group_id, &id),
                    id,
                    mime: r.get(1)?,
                    size_bytes: size_bytes.max(0) as u64,
                    width: width.and_then(|v| u32::try_from(v).ok()),
                    height: height.and_then(|v| u32::try_from(v).ok()),
                    alt: r.get(5)?,
                    sha256: r.get(6)?,
                })
            })
            .optional()?;
        match row {
            Some(att) => out.push(att),
            None => return Ok(Err(ImageSayError::NotFound)),
        }
    }
    Ok(Ok(out))
}

/// Link validated image attachments to a newly stored message.
pub(crate) fn attach_to_message(
    conn: &Connection,
    message_id: &str,
    attachments: &[ImageAttachment],
) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare(
        "INSERT INTO message_images (message_id, attachment_id, position)
         VALUES (?1, ?2, ?3)",
    )?;
    for (idx, att) in attachments.iter().enumerate() {
        stmt.execute(params![message_id, att.id, idx as i64])?;
    }
    Ok(())
}

/// Batch-load grouped image attachments for a set of message ids (ordered by position).
pub(crate) fn load_for_messages(
    conn: &Connection,
    group_id: &str,
    message_ids: &[String],
) -> rusqlite::Result<HashMap<String, Vec<ImageAttachment>>> {
    if message_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let ids_json = serde_json::to_string(message_ids).expect("message ids serialize");
    let mut stmt = conn.prepare(
        "SELECT mi.message_id, a.id, a.mime, a.size_bytes, a.width, a.height, a.alt, a.sha256
         FROM message_images mi
         JOIN image_attachments a ON a.id = mi.attachment_id
         WHERE mi.message_id IN (SELECT value FROM json_each(?1))
           AND a.group_id = ?2
         ORDER BY mi.message_id, mi.position ASC",
    )?;
    let mut map: HashMap<String, Vec<ImageAttachment>> = HashMap::new();
    let rows = stmt.query_map(params![ids_json, group_id], |r| {
        let msg_id: String = r.get(0)?;
        let id: String = r.get(1)?;
        let size_bytes: i64 = r.get(3)?;
        let width: Option<i64> = r.get(4)?;
        let height: Option<i64> = r.get(5)?;
        Ok((
            msg_id,
            ImageAttachment {
                url: attachment_url(group_id, &id),
                id,
                mime: r.get(2)?,
                size_bytes: size_bytes.max(0) as u64,
                width: width.and_then(|v| u32::try_from(v).ok()),
                height: height.and_then(|v| u32::try_from(v).ok()),
                alt: r.get(6)?,
                sha256: r.get(7)?,
            },
        ))
    })?;
    for row in rows {
        let (msg_id, att) = row?;
        map.entry(msg_id).or_default().push(att);
    }
    Ok(map)
}

pub(crate) fn attachment_url(group_id: &str, id: &str) -> String {
    format!("/api/groups/{group_id}/attachments/images/{id}")
}

/// `POST /api/groups/{id}/attachments/images`
pub(crate) async fn upload_image(
    State(state): State<AppState>,
    axum::Extension(user): axum::Extension<crate::users::CurrentUser>,
    AxumPath(group_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    {
        let conn = lock_db(&state);
        match groups::user_can_see_group(&conn, &group_id, &user) {
            Ok(None) => {
                return error_response(StatusCode::NOT_FOUND, host_text::GROUP_NOT_FOUND);
            }
            Ok(Some(false)) => {
                return error_response(StatusCode::FORBIDDEN, host_text::NOT_GROUP_MEMBER);
            }
            Ok(Some(true)) => {}
            Err(err) => return db_error(err),
        }
    }

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let raw_bytes: Bytes = match axum::body::to_bytes(body, UPLOAD_BODY_LIMIT).await {
        Ok(b) => b,
        Err(_) => {
            return error_response(StatusCode::PAYLOAD_TOO_LARGE, host_text::IMAGE_TOO_LARGE);
        }
    };

    let (file_bytes, declared_mime, alt_raw) = if content_type
        .to_ascii_lowercase()
        .starts_with("multipart/form-data")
    {
        let Some(boundary) = parse_multipart_boundary(&content_type) else {
            return error_response(StatusCode::BAD_REQUEST, host_text::UNSUPPORTED_IMAGE_TYPE);
        };
        let Some(parsed) = parse_multipart(&raw_bytes, &boundary) else {
            return error_response(StatusCode::BAD_REQUEST, host_text::UNSUPPORTED_IMAGE_TYPE);
        };
        let alt = parsed.alt.or_else(|| query.get("alt").cloned());
        (parsed.file, parsed.file_content_type, alt)
    } else {
        if !is_allowed_image_mime(&content_type) {
            return error_response(StatusCode::BAD_REQUEST, host_text::UNSUPPORTED_IMAGE_TYPE);
        }
        (
            raw_bytes.to_vec(),
            Some(content_type.clone()),
            query.get("alt").cloned(),
        )
    };

    if file_bytes.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, host_text::UNSUPPORTED_IMAGE_TYPE);
    }
    if file_bytes.len() > IMAGE_ATTACHMENT_MAX_BYTES {
        return error_response(StatusCode::PAYLOAD_TOO_LARGE, host_text::IMAGE_TOO_LARGE);
    }

    let Some((detected_mime, dims)) = detect_image_mime(&file_bytes) else {
        return error_response(StatusCode::BAD_REQUEST, host_text::UNSUPPORTED_IMAGE_TYPE);
    };

    // If caller declared a specific MIME type (not generic octet-stream), it must be allowed
    // and match the magic-byte detected format.
    if let Some(decl) = declared_mime.as_deref() {
        let base = decl.split(';').next().unwrap_or("").trim();
        if !base.is_empty()
            && !base.eq_ignore_ascii_case("application/octet-stream")
            && (!is_allowed_image_mime(base) || !base.eq_ignore_ascii_case(detected_mime))
        {
            return error_response(StatusCode::BAD_REQUEST, host_text::UNSUPPORTED_IMAGE_TYPE);
        }
    }

    let alt = match alt_raw
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        Some(a) if a.chars().count() > IMAGE_ATTACHMENT_ALT_MAX => {
            return error_response(StatusCode::BAD_REQUEST, "图片说明文字不能超过 200 个字符");
        }
        other => other,
    };

    let id = new_id();
    let sha256 = robroz_policy::sha256_hex(&file_bytes);
    let size_bytes = file_bytes.len() as u64;
    let width = dims.map(|(w, _)| w);
    let height = dims.map(|(_, h)| h);
    let now = now_rfc3339();

    let conn = lock_db(&state);
    let insert = conn.execute(
        "INSERT INTO image_attachments
            (id, group_id, uploader_user_id, mime, size_bytes, width, height, alt, sha256, data, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            id,
            group_id,
            user.0,
            detected_mime,
            size_bytes as i64,
            width.map(i64::from),
            height.map(i64::from),
            alt,
            sha256,
            file_bytes,
            now
        ],
    );
    drop(conn);
    if let Err(err) = insert {
        return db_error(err);
    }

    let attachment = ImageAttachment {
        url: attachment_url(&group_id, &id),
        id,
        mime: detected_mime.to_string(),
        size_bytes,
        width,
        height,
        alt,
        sha256,
    };
    (StatusCode::CREATED, Json(attachment)).into_response()
}

/// `GET /api/groups/{id}/attachments/images/{attachmentId}`
pub(crate) async fn get_image(
    State(state): State<AppState>,
    axum::Extension(user): axum::Extension<crate::users::CurrentUser>,
    AxumPath((group_id, attachment_id)): AxumPath<(String, String)>,
) -> Response {
    let conn = lock_db(&state);
    match groups::user_can_see_group(&conn, &group_id, &user) {
        Ok(None) => return error_response(StatusCode::NOT_FOUND, host_text::GROUP_NOT_FOUND),
        Ok(Some(false)) => {
            return error_response(StatusCode::FORBIDDEN, host_text::NOT_GROUP_MEMBER)
        }
        Ok(Some(true)) => {}
        Err(err) => return db_error(err),
    }

    let row: Option<(String, Vec<u8>)> = match conn
        .query_row(
            "SELECT mime, data FROM image_attachments WHERE id = ?1 AND group_id = ?2",
            params![attachment_id, group_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
    {
        Ok(r) => r,
        Err(err) => return db_error(err),
    };
    drop(conn);

    let Some((mime, data)) = row else {
        return error_response(StatusCode::NOT_FOUND, host_text::IMAGE_ATTACHMENT_NOT_FOUND);
    };

    let mut resp = Response::new(Body::from(data));
    *resp.status_mut() = StatusCode::OK;
    let headers = resp.headers_mut();
    if let Ok(val) = HeaderValue::from_str(&mime) {
        headers.insert(header::CONTENT_TYPE, val);
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=86400"),
    );
    resp
}

// ---------- Magic-byte sniffing & lightweight dimension parsing ----------

/// Detect one of the four allowed raster image formats by magic bytes and, when
/// available in the header, extract `(width, height)`.
pub(crate) fn detect_image_mime(bytes: &[u8]) -> Option<(&'static str, Option<(u32, u32)>)> {
    // PNG: 89 50 4E 47 0D 0A 1A 0A
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        let dims = if bytes.len() >= 24 && &bytes[12..16] == b"IHDR" {
            let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
            let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
            (w > 0 && h > 0).then_some((w, h))
        } else {
            None
        };
        return Some(("image/png", dims));
    }
    // JPEG: FF D8 FF
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some(("image/jpeg", parse_jpeg_dims(bytes)));
    }
    // GIF: GIF87a / GIF89a
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        let dims = if bytes.len() >= 10 {
            let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
            let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
            (w > 0 && h > 0).then_some((w, h))
        } else {
            None
        };
        return Some(("image/gif", dims));
    }
    // WebP: RIFF....WEBP
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(("image/webp", parse_webp_dims(bytes)));
    }
    None
}

fn parse_jpeg_dims(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut i = 2;
    while i + 4 <= bytes.len() {
        if bytes[i] != 0xFF {
            return None;
        }
        while i < bytes.len() && bytes[i] == 0xFF {
            i += 1;
        }
        if i >= bytes.len() {
            return None;
        }
        let marker = bytes[i];
        i += 1;
        if marker == 0xD9 || marker == 0xDA {
            return None;
        }
        if (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }
        if i + 2 > bytes.len() {
            return None;
        }
        let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
        if seg_len < 2 || i + seg_len > bytes.len() {
            return None;
        }
        // SOF0 / SOF1 / SOF2
        if matches!(marker, 0xC0..=0xC2) && seg_len >= 7 {
            let h = u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]) as u32;
            let w = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
            return (w > 0 && h > 0).then_some((w, h));
        }
        i += seg_len;
    }
    None
}

fn parse_webp_dims(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 16 {
        return None;
    }
    match &bytes[12..16] {
        b"VP8X" if bytes.len() >= 30 => {
            let w = 1 + (bytes[24] as u32 | ((bytes[25] as u32) << 8) | ((bytes[26] as u32) << 16));
            let h = 1 + (bytes[27] as u32 | ((bytes[28] as u32) << 8) | ((bytes[29] as u32) << 16));
            Some((w, h))
        }
        b"VP8 " if bytes.len() >= 30 && &bytes[23..26] == b"\x9d\x01\x2a" => {
            let w = (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3fff) as u32;
            let h = (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3fff) as u32;
            (w > 0 && h > 0).then_some((w, h))
        }
        b"VP8L" if bytes.len() >= 25 && bytes[20] == 0x2f => {
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let w = (bits & 0x3fff) + 1;
            let h = ((bits >> 14) & 0x3fff) + 1;
            Some((w, h))
        }
        _ => None,
    }
}

// ---------- Minimal RFC 7578 multipart/form-data parser ----------

struct ParsedMultipart {
    file: Vec<u8>,
    file_content_type: Option<String>,
    alt: Option<String>,
}

fn parse_multipart_boundary(content_type: &str) -> Option<String> {
    for param in content_type.split(';').skip(1) {
        let trimmed = param.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim().eq_ignore_ascii_case("boundary") {
                let val = v.trim().trim_matches('"');
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn parse_multipart(body: &[u8], boundary: &str) -> Option<ParsedMultipart> {
    let delim = format!("--{boundary}").into_bytes();
    let mut positions = Vec::new();
    let mut search_from = 0;
    while let Some(rel) = find_subslice(&body[search_from..], &delim) {
        let pos = search_from + rel;
        positions.push(pos);
        search_from = pos + delim.len();
    }
    if positions.len() < 2 {
        return None;
    }

    let mut file: Option<Vec<u8>> = None;
    let mut file_content_type: Option<String> = None;
    let mut alt: Option<String> = None;

    for pair in positions.windows(2) {
        let part_start = pair[0] + delim.len();
        let mut part_end = pair[1];
        if part_start + 2 <= body.len() && &body[part_start..part_start + 2] == b"--" {
            break;
        }
        let mut cursor = part_start;
        if cursor + 2 <= body.len() && &body[cursor..cursor + 2] == b"\r\n" {
            cursor += 2;
        } else if cursor < body.len() && body[cursor] == b'\n' {
            cursor += 1;
        }
        if part_end >= 2 && &body[part_end - 2..part_end] == b"\r\n" {
            part_end -= 2;
        } else if part_end >= 1 && body[part_end - 1] == b'\n' {
            part_end -= 1;
        }
        if cursor >= part_end {
            continue;
        }
        let part = &body[cursor..part_end];
        let (header_bytes, payload) = if let Some(sep) = find_subslice(part, b"\r\n\r\n") {
            (&part[..sep], &part[sep + 4..])
        } else if let Some(sep) = find_subslice(part, b"\n\n") {
            (&part[..sep], &part[sep + 2..])
        } else {
            continue;
        };

        let headers_str = std::str::from_utf8(header_bytes).ok()?;
        let mut field_name: Option<String> = None;
        let mut part_ct: Option<String> = None;
        for line in headers_str.lines() {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-disposition") {
                    field_name = extract_disposition_name(v);
                } else if k.trim().eq_ignore_ascii_case("content-type") {
                    part_ct = Some(v.trim().to_string());
                }
            }
        }
        match field_name.as_deref() {
            Some("file") => {
                file = Some(payload.to_vec());
                file_content_type = part_ct;
            }
            Some("alt") => {
                if let Ok(s) = std::str::from_utf8(payload) {
                    alt = Some(s.to_string());
                }
            }
            _ => {}
        }
    }

    Some(ParsedMultipart {
        file: file?,
        file_content_type,
        alt,
    })
}

fn extract_disposition_name(header_val: &str) -> Option<String> {
    for param in header_val.split(';') {
        if let Some((k, v)) = param.trim().split_once('=') {
            if k.trim().eq_ignore_ascii_case("name") {
                return Some(v.trim().trim_matches('"').to_string());
            }
        }
    }
    None
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}
