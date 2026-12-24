//! Wave 3 P2-2: Mobile voice input transcription (`contract-v0.4.6`).
//!
//! - `POST /api/groups/{id}/voice/transcribe` (group-member only): accepts either
//!   `multipart/form-data` (field `file`, optional `language`, optional `durationMs`)
//!   or a raw audio body with an allowed `Content-Type` (optional `?language=&durationMs=`).
//! - Enforces size <= `VOICE_ATTACHMENT_MAX_BYTES` (10 MiB), duration <=
//!   `VOICE_DURATION_MAX_MS` (5 min), allowed MIME + magic bytes verification.
//! - Calls an OpenAI-compatible transcription endpoint configured via
//!   `ROBROZ_TRANSCRIBE_URL` (optional `ROBROZ_TRANSCRIBE_API_KEY` &
//!   `ROBROZ_TRANSCRIBE_MODEL`). Returns `503 transcription_unavailable` when
//!   unconfigured or unreachable.

use std::collections::HashMap;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Extension;
use robroz_contract::{
    host_text, is_allowed_voice_mime, VoiceTranscript, VOICE_ATTACHMENT_MAX_BYTES,
    VOICE_DURATION_MAX_MS,
};
use serde_json::Value;

use crate::extract::{Json, Path as AxumPath};
use crate::users::CurrentUser;
use crate::{db_error, error_response, groups, lock_db, new_id, AppState};

/// Max raw HTTP body accepted on the voice transcription endpoint (10 MiB + 1 MiB multipart framing).
pub(crate) const UPLOAD_BODY_LIMIT: usize = VOICE_ATTACHMENT_MAX_BYTES + 1024 * 1024;

/// `POST /api/groups/{id}/voice/transcribe`
pub(crate) async fn transcribe(
    State(state): State<AppState>,
    AxumPath(group_id): AxumPath<String>,
    Extension(user): Extension<CurrentUser>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    {
        let conn = lock_db(&state);
        match groups::user_can_see_group(&conn, &group_id, &user) {
            Ok(None) => return error_response(StatusCode::NOT_FOUND, host_text::GROUP_NOT_FOUND),
            Ok(Some(false)) => {
                return error_response(StatusCode::FORBIDDEN, host_text::NOT_GROUP_MEMBER)
            }
            Ok(Some(true)) => {}
            Err(err) => return db_error(err),
        }
    }

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    let (file_bytes, declared_mime, language_raw, duration_raw) = if let Some(boundary) =
        parse_multipart_boundary(content_type)
    {
        match parse_multipart(&body, &boundary) {
            Some(parsed) => (
                parsed.file,
                parsed.file_content_type,
                parsed.language.or_else(|| query.get("language").cloned()),
                parsed
                    .duration_ms
                    .or_else(|| query.get("durationMs").cloned()),
            ),
            None => {
                return error_response(StatusCode::BAD_REQUEST, host_text::UNSUPPORTED_AUDIO_TYPE);
            }
        }
    } else {
        (
            body.to_vec(),
            (!content_type.is_empty()).then(|| content_type.to_string()),
            query.get("language").cloned(),
            query.get("durationMs").cloned(),
        )
    };

    if file_bytes.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, host_text::UNSUPPORTED_AUDIO_TYPE);
    }
    if file_bytes.len() > VOICE_ATTACHMENT_MAX_BYTES {
        return error_response(StatusCode::PAYLOAD_TOO_LARGE, host_text::AUDIO_TOO_LARGE);
    }

    let duration_ms: Option<u32> = match duration_raw
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match raw.parse::<u64>() {
            Ok(ms) if ms > VOICE_DURATION_MAX_MS as u64 => {
                return error_response(StatusCode::BAD_REQUEST, host_text::AUDIO_TOO_LONG);
            }
            Ok(ms) => Some(ms as u32),
            Err(_) => return error_response(StatusCode::BAD_REQUEST, host_text::AUDIO_TOO_LONG),
        },
        None => None,
    };

    let Some(detected_mime) = detect_audio_mime(&file_bytes) else {
        return error_response(StatusCode::BAD_REQUEST, host_text::UNSUPPORTED_AUDIO_TYPE);
    };

    if let Some(decl) = declared_mime.as_deref() {
        let base = decl.split(';').next().unwrap_or("").trim();
        if !base.is_empty()
            && !base.eq_ignore_ascii_case("application/octet-stream")
            && !is_allowed_voice_mime(base)
        {
            return error_response(StatusCode::BAD_REQUEST, host_text::UNSUPPORTED_AUDIO_TYPE);
        }
    }

    let language = language_raw
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s.len() <= 32);

    let Some(endpoint) = std::env::var("ROBROZ_TRANSCRIBE_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            host_text::TRANSCRIPTION_UNAVAILABLE,
        );
    };
    let api_key = std::env::var("ROBROZ_TRANSCRIBE_API_KEY")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let model = std::env::var("ROBROZ_TRANSCRIBE_MODEL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "whisper-1".to_string());

    let size_bytes = file_bytes.len() as u64;
    let sha256 = robroz_policy::sha256_hex(&file_bytes);
    let mime_str = detected_mime.to_string();
    let lang_for_call = language.clone();

    let result = tokio::task::spawn_blocking(move || {
        call_transcribe_endpoint(
            &endpoint,
            api_key.as_deref(),
            &model,
            &file_bytes,
            &mime_str,
            lang_for_call.as_deref(),
        )
    })
    .await;

    let (text, detected_lang) = match result {
        Ok(Ok(pair)) => pair,
        _ => {
            return error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                host_text::TRANSCRIPTION_UNAVAILABLE,
            );
        }
    };

    let transcript = VoiceTranscript {
        id: new_id(),
        text,
        mime: detected_mime.to_string(),
        size_bytes,
        duration_ms,
        language: detected_lang.or(language),
        sha256,
    };
    (StatusCode::OK, Json(transcript)).into_response()
}

fn extension_for_mime(mime: &str) -> &'static str {
    match mime {
        "audio/webm" => "webm",
        "audio/ogg" => "ogg",
        "audio/mpeg" => "mp3",
        "audio/mp4" => "m4a",
        "audio/wav" => "wav",
        "audio/aac" => "aac",
        _ => "bin",
    }
}

fn call_transcribe_endpoint(
    endpoint: &str,
    api_key: Option<&str>,
    model: &str,
    bytes: &[u8],
    mime: &str,
    language: Option<&str>,
) -> Result<(String, Option<String>), String> {
    let boundary = format!("----robrozVoice{}", new_id().replace('-', ""));
    let ext = extension_for_mime(mime);
    let mut body = Vec::with_capacity(bytes.len() + 512);

    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n"
        )
        .as_bytes(),
    );
    if let Some(lang) = language {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\n{lang}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"voice.{ext}\"\r\nContent-Type: {mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(30)))
        .build()
        .new_agent();

    let mut req = agent.post(endpoint).header(
        "Content-Type",
        &format!("multipart/form-data; boundary={boundary}"),
    );
    if let Some(key) = api_key {
        req = req.header("Authorization", &format!("Bearer {key}"));
    }

    let mut resp = req.send(&body[..]).map_err(|e| e.to_string())?;
    let resp_text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| e.to_string())?;
    let parsed: Value = serde_json::from_str(&resp_text).map_err(|e| e.to_string())?;
    let text = parsed
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing text field".to_string())?
        .trim()
        .to_string();
    let lang = parsed
        .get("language")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Ok((text, lang))
}

/// Detect audio MIME type from magic bytes.
pub(crate) fn detect_audio_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 4 {
        return None;
    }
    // WebM / Matroska EBML header: 1A 45 DF A3
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some("audio/webm");
    }
    // Ogg: "OggS"
    if bytes.starts_with(b"OggS") {
        return Some("audio/ogg");
    }
    // WAV: "RIFF" .... "WAVE"
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WAVE" {
        return Some("audio/wav");
    }
    // MP4 / M4A: .... "ftyp"
    if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        return Some("audio/mp4");
    }
    // MP3: "ID3" or MPEG Layer III frame sync (FF FB / FF F3 / FF F2 / FF E3)
    if bytes.starts_with(b"ID3")
        || (bytes[0] == 0xFF && matches!(bytes[1], 0xFB | 0xF3 | 0xF2 | 0xE3))
    {
        return Some("audio/mpeg");
    }
    // AAC ADTS frame sync: FF F1 or FF F9
    if bytes[0] == 0xFF && matches!(bytes[1], 0xF1 | 0xF9) {
        return Some("audio/aac");
    }
    None
}

struct ParsedMultipart {
    file: Vec<u8>,
    file_content_type: Option<String>,
    language: Option<String>,
    duration_ms: Option<String>,
}

fn parse_multipart_boundary(content_type: &str) -> Option<String> {
    let lower = content_type.to_ascii_lowercase();
    if !lower.starts_with("multipart/form-data") {
        return None;
    }
    for param in content_type.split(';').skip(1) {
        if let Some((k, v)) = param.trim().split_once('=') {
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

    let mut file = None;
    let mut file_content_type = None;
    let mut language = None;
    let mut duration_ms = None;

    for pair in positions.windows(2) {
        let mut start = pair[0] + delim.len();
        let mut end = pair[1];
        if start + 2 <= end && &body[start..start + 2] == b"\r\n" {
            start += 2;
        } else if start < end && body[start] == b'\n' {
            start += 1;
        }
        if end >= start + 2 && &body[end - 2..end] == b"\r\n" {
            end -= 2;
        } else if end > start && body[end - 1] == b'\n' {
            end -= 1;
        }
        if start >= end {
            continue;
        }
        let part = &body[start..end];
        let (header_bytes, payload) = if let Some(idx) = find_subslice(part, b"\r\n\r\n") {
            (&part[..idx], &part[idx + 4..])
        } else if let Some(idx) = find_subslice(part, b"\n\n") {
            (&part[..idx], &part[idx + 2..])
        } else {
            continue;
        };

        let header_str = std::str::from_utf8(header_bytes).ok()?;
        let mut field_name = None;
        let mut part_ct = None;
        for line in header_str.lines() {
            if let Some((k, v)) = line.split_once(':') {
                let kl = k.trim().to_ascii_lowercase();
                if kl == "content-disposition" {
                    field_name = extract_disposition_name(v);
                } else if kl == "content-type" {
                    part_ct = Some(v.trim().to_string());
                }
            }
        }

        match field_name.as_deref() {
            Some("file") => {
                file = Some(payload.to_vec());
                file_content_type = part_ct;
            }
            Some("language") => {
                if let Ok(s) = std::str::from_utf8(payload) {
                    language = Some(s.to_string());
                }
            }
            Some("durationMs") => {
                if let Ok(s) = std::str::from_utf8(payload) {
                    duration_ms = Some(s.to_string());
                }
            }
            _ => {}
        }
    }

    Some(ParsedMultipart {
        file: file?,
        file_content_type,
        language,
        duration_ms,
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
