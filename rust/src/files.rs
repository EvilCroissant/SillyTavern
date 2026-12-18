use crate::accounts::Profile;

use std::{
    fs, io,
    io::Write,
    path::{Path, PathBuf},
};

use axum::{
    Json, Router,
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    routing::post,
};
use base64::{
    Engine, alphabet,
    engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD},
};
use serde_json::{Map, Value, json};

use crate::{ApiError, ApiResult, AppState, storage};

const UNSAFE_EXTENSIONS: &[&str] = &[
    "php",
    "exe",
    "com",
    "dll",
    "pif",
    "application",
    "gadget",
    "msi",
    "jar",
    "cmd",
    "bat",
    "reg",
    "sh",
    "py",
    "js",
    "jse",
    "jsp",
    "pdf",
    "html",
    "htm",
    "hta",
    "vb",
    "vbs",
    "vbe",
    "cpl",
    "msc",
    "scr",
    "sql",
    "iso",
    "img",
    "dmg",
    "ps1",
    "ps1xml",
    "ps2",
    "ps2xml",
    "psc1",
    "psc2",
    "msh",
    "msh1",
    "msh2",
    "mshxml",
    "msh1xml",
    "msh2xml",
    "scf",
    "lnk",
    "inf",
    "doc",
    "docm",
    "docx",
    "dot",
    "dotm",
    "dotx",
    "xls",
    "xlsm",
    "xlsx",
    "xlt",
    "xltm",
    "xltx",
    "xlam",
    "ppt",
    "pptm",
    "pptx",
    "pot",
    "potm",
    "potx",
    "ppam",
    "ppsx",
    "ppsm",
    "pps",
    "sldx",
    "sldm",
    "ws",
];

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/files/sanitize-filename", post(sanitize_filename))
        .route("/api/files/upload", post(upload))
        .route("/api/files/delete", post(delete))
        .route("/api/files/verify", post(verify))
}

fn text_response(status: StatusCode, message: &'static str) -> Response {
    (status, Html(message)).into_response()
}

async fn sanitize_filename(Json(body): Json<Value>) -> Response {
    let name = storage::string_coercion(body.get("fileName"));
    if name.is_empty() {
        return text_response(StatusCode::BAD_REQUEST, "No fileName specified");
    }
    Json(json!({ "fileName": storage::sanitize_filename(&name) })).into_response()
}

fn validate_name(name: &str) -> Result<(), &'static str> {
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err("Illegal character in filename; only alphanumeric, '_', '-' are accepted.");
    }
    let extension = Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    if UNSAFE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str()) {
        return Err("Forbidden file extension.");
    }
    if name.starts_with('.') {
        return Err("Filename cannot start with '.'");
    }
    if storage::sanitize_filename(name) != name {
        return Err("Reserved or long filename.");
    }
    Ok(())
}

// Buffer.from(value, 'base64') accepts URL-safe input, whitespace and omitted padding.
pub(crate) fn decode_base64(data: &str) -> ApiResult<Vec<u8>> {
    if let Ok(decoded) = STANDARD.decode(data) {
        return Ok(decoded);
    }
    let mut digits: Vec<u8> = data
        .bytes()
        .take_while(|&byte| byte != b'=')
        .filter_map(|byte| match byte {
            b'-' => Some(b'+'),
            b'_' => Some(b'/'),
            b'+' | b'/' => Some(byte),
            _ if byte.is_ascii_alphanumeric() => Some(byte),
            _ => None,
        })
        .collect();
    if digits.len() % 4 == 1 {
        digits.pop();
    }
    const LENIENT: GeneralPurpose = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new()
            .with_decode_allow_trailing_bits(true)
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::RequireNone),
    );
    LENIENT.decode(digits).map_err(ApiError::internal)
}

async fn upload(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Response> {
    let Ok(name) = storage::string(&body, "name") else {
        return Ok(text_response(
            StatusCode::BAD_REQUEST,
            "No upload name specified",
        ));
    };
    let Ok(data) = storage::string(&body, "data") else {
        return Ok(text_response(
            StatusCode::BAD_REQUEST,
            "No upload data specified",
        ));
    };
    if let Err(message) = validate_name(name) {
        return Ok(text_response(StatusCode::BAD_REQUEST, message));
    }
    let name = name.to_owned();
    let data = data.to_owned();
    storage::blocking(move || {
        let bytes = decode_base64(&data)?;
        let _lock = app.user_data.writes.blocking_lock();
        let target = storage::path(&app.user_data.profile, &["user", "files", &name])?;
        storage::atomic_write(&target, |writer| writer.write_all(&bytes))?;
        Ok(Json(json!({ "path": format!("/user/files/{name}") })).into_response())
    })
    .await
}

fn attachment_path(profile: &Path, value: &str) -> Option<PathBuf> {
    let mut parts = Vec::new();
    for part in value.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(part),
        }
    }
    if !parts.starts_with(&["user", "files"]) {
        return None;
    }
    storage::safe_path(profile, &parts).ok()
}

async fn delete(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Response> {
    storage::blocking(move || {
        let Ok(url) = storage::string(&body, "path") else {
            return Ok(text_response(StatusCode::BAD_REQUEST, "No path specified"));
        };
        let _lock = app.user_data.writes.blocking_lock();
        let Some(target) = attachment_path(&app.user_data.profile, url) else {
            return Ok(text_response(StatusCode::BAD_REQUEST, "Invalid path"));
        };
        match fs::remove_file(target) {
            Ok(()) => Ok(text_response(StatusCode::OK, "OK")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Ok(text_response(StatusCode::NOT_FOUND, "File not found"))
            }
            Err(error) => Err(ApiError::internal(error)),
        }
    })
    .await
}

async fn verify(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Response> {
    let Some(urls) = body["urls"].as_array() else {
        return Ok(text_response(StatusCode::BAD_REQUEST, "No URLs specified"));
    };
    let urls = urls.clone();
    storage::blocking(move || {
        let mut result = Map::new();
        for url in urls {
            let Some(url) = url.as_str() else {
                return Ok(text_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal Server Error",
                ));
            };
            if let Some(target) = attachment_path(&app.user_data.profile, url) {
                result.insert(url.to_owned(), json!(target.exists()));
            }
        }
        Ok(Json(result).into_response())
    })
    .await
}
