use crate::accounts::Profile;

use std::{
    collections::HashMap,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use axum::{
    Json, Router,
    extract::Request,
    http::{HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::{ApiError, ApiResult, App, AppState, catalog, characters::encode_uri, chats, storage};

const PREFIX: &str = "chat_";
const OVERWRITE_PREFIX: &str = "chat_pre_overwrite_";

#[derive(Default)]
pub struct BackupQueue(HashMap<String, BackupWindow>);

struct BackupWindow {
    token: Instant,
    pending: Option<File>,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/backups/chat/get", post(list))
        .route("/api/backups/chat/delete", post(delete))
        .route("/api/backups/chat/download", post(download))
}

fn backup_key(name: &str) -> String {
    let mut key = storage::sanitize_filename(name)
        .encode_utf16()
        .map(|digit| {
            u8::try_from(digit)
                .ok()
                .filter(u8::is_ascii_alphanumeric)
                .map_or('_', |byte| byte.to_ascii_lowercase() as char)
        })
        .collect::<String>();
    if !name.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
        key.push('_');
        key.push_str(&storage::sha256_hex(name.as_bytes())[..8]);
    }
    key
}

fn quota(app: &App, config: &str, default: f64) -> f64 {
    let value = catalog::config_json(&app.config, config, json!(default));
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .unwrap_or(default)
}

fn prune(app: &App, directory: &Path, prefix: &str, limit: usize) -> ApiResult<()> {
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_file() && entry.file_name().to_string_lossy().starts_with(prefix) {
            files.push(entry.path());
        }
    }
    let count = files.len().saturating_sub(limit);
    if count != 0 {
        let mut files = files
            .into_iter()
            .map(|path| {
                let modified = fs::metadata(&path)?
                    .modified()
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                Ok((modified, path))
            })
            .collect::<io::Result<Vec<_>>>()?;
        files.sort_unstable();
        for (_, path) in files.into_iter().take(count) {
            match fs::remove_file(&path) {
                Ok(()) => app.user_data.previews.blocking_lock().invalidate(&path),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

fn backup(app: &App, key: &str, source: &mut File, overwrite: bool) -> ApiResult<()> {
    let prefix = if overwrite { OVERWRITE_PREFIX } else { PREFIX };
    let date = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let id = if overwrite {
        format!("{date}-{}", uuid::Uuid::new_v4())
    } else {
        date.to_string()
    };
    let directory = storage::path(&app.user_data.profile, &["backups"])?;
    let target = storage::path(&directory, &[&format!("{prefix}{key}_{id}.jsonl")])?;
    storage::atomic_write(&target, |output| io::copy(source, output).map(|_| ()))?;
    app.user_data.previews.blocking_lock().invalidate(&target);
    let common = quota(app, "backups.common.numberOfBackups", 50.0).max(0.0) as usize;
    prune(app, &directory, &format!("{prefix}{key}_"), common)?;
    let total = quota(app, "backups.chat.maxTotalBackups", -1.0);
    if total >= 0.0 {
        prune(app, &directory, prefix, total as usize)?;
    }
    Ok(())
}

pub fn preserve_before_overwrite(app: &App, name: &str, path: &Path) -> ApiResult<()> {
    let mut source = match File::open(path) {
        Ok(source) => source,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if source.metadata()?.len() > 0 {
        backup(app, &backup_key(name), &mut source, true)?;
    }
    Ok(())
}

pub fn schedule(app: &AppState, name: &str, path: &Path, runtime: &tokio::runtime::Handle) {
    let key = backup_key(name);
    let mut source = match File::open(path) {
        Ok(source) => source,
        Err(error) => {
            eprintln!("Could not open saved chat for backup: {error}");
            return;
        }
    };
    let milliseconds =
        quota(app, "backups.chat.throttleInterval", 10_000.0).clamp(0.0, i32::MAX as f64) as u64;
    let interval = Duration::from_millis(milliseconds);
    let token = Instant::now();
    {
        let mut queue = app
            .user_data
            .chat_backups
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(window) = queue.0.get_mut(name) {
            window.pending = Some(source);
            return;
        }
        if !interval.is_zero() {
            queue.0.insert(
                name.to_owned(),
                BackupWindow {
                    token,
                    pending: None,
                },
            );
        }
    }
    if let Err(error) = backup(app, &key, &mut source, false) {
        eprintln!("Could not back up chat: {}", error.1);
    }
    if !interval.is_zero() {
        let app = app.downgrade();
        let name = name.to_owned();
        runtime.spawn(async move {
            tokio::time::sleep(interval.saturating_sub(token.elapsed())).await;
            if let Some(app) = app.upgrade() {
                let _ = storage::blocking(move || {
                    let _lock = app.user_data.writes.blocking_lock();
                    let next = {
                        let mut queue = app
                            .user_data
                            .chat_backups
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        if !queue
                            .0
                            .get(&name)
                            .is_some_and(|window| window.token == token)
                        {
                            return Ok(());
                        }
                        queue.0.remove(&name).and_then(|window| window.pending)
                    };
                    if let Some(mut source) = next
                        && let Err(error) = backup(&app, &key, &mut source, false)
                    {
                        eprintln!("Could not back up chat: {}", error.1);
                    }
                    Ok(())
                })
                .await;
            }
        });
    }
}

pub fn flush(app: &App) {
    let _lock = app.user_data.writes.blocking_lock();
    let entries = {
        let mut queue = app
            .user_data
            .chat_backups
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        std::mem::take(&mut queue.0)
    };
    for (name, window) in entries {
        if let Some(mut source) = window.pending
            && let Err(error) = backup(app, &backup_key(&name), &mut source, false)
        {
            eprintln!("Could not flush chat backup: {}", error.1);
        }
    }
}

pub fn discard(app: &App) {
    app.user_data.chat_backups.lock().unwrap().0.clear();
}

async fn list(Profile(app): Profile) -> ApiResult<Response> {
    storage::blocking(move || {
        let directory = storage::path(&app.user_data.profile, &["backups"])?;
        let mut entries = Vec::new();
        for name in storage::list(&directory, "jsonl")?
            .into_iter()
            .filter(|name| name.starts_with(PREFIX))
        {
            let path = storage::path(&directory, &[&name])?;
            match chats::preview(&app, &path, &name, false, &[]) {
                Ok(entry) => entries.push(entry),
                Err(ApiError(StatusCode::NOT_FOUND, _)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(Json(entries).into_response())
    })
    .await
}

fn requested_backup(app: &App, body: &Value) -> Option<(String, PathBuf)> {
    let name = storage::sanitize_filename(body["name"].as_str()?);
    if !name.starts_with(PREFIX) || !name.ends_with(".jsonl") {
        return None;
    }
    let path = storage::path(&app.user_data.profile, &["backups", &name]).ok()?;
    Some((name, path))
}

async fn delete(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Response> {
    storage::blocking(move || {
        let Some((_, path)) = requested_backup(&app, &body) else {
            return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
        };
        let _lock = app.user_data.writes.blocking_lock();
        match fs::remove_file(&path) {
            Ok(()) => {
                app.user_data.previews.blocking_lock().invalidate(&path);
                Ok((StatusCode::OK, "OK").into_response())
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                Ok((StatusCode::NOT_FOUND, "Not Found").into_response())
            }
            Err(err) => Err(err.into()),
        }
    })
    .await
}

async fn download(Profile(app): Profile, request: Request) -> ApiResult<Response> {
    use axum::extract::FromRequest;
    let (mut parts, body) = request.into_parts();
    let Json(body) = Json::<Value>::from_request(Request::from_parts(parts.clone(), body), &app)
        .await
        .map_err(|_| ApiError::bad("Invalid chat backup request"))?;
    let Some((name, path)) = requested_backup(&app, &body) else {
        return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
    };
    parts.method = Method::GET;
    let mut response = ServeFile::new(path)
        .oneshot(Request::from_parts(parts, axum::body::Body::empty()))
        .await
        .map_err(ApiError::internal)?
        .into_response();
    if response.status() == StatusCode::NOT_FOUND {
        return Ok((StatusCode::NOT_FOUND, "Not Found").into_response());
    }
    let fallback: String = name
        .chars()
        .map(|ch| if ch.is_ascii() { ch } else { '?' })
        .collect();
    let mut disposition = format!("attachment; filename=\"{fallback}\"");
    if fallback != name || name.contains('%') {
        disposition.push_str(&format!("; filename*=UTF-8''{}", encode_uri(&name)));
    }
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&disposition).map_err(ApiError::internal)?,
    );
    if Path::new(&name)
        .extension()
        .is_some_and(|ext| ext == "jsonl")
    {
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        );
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::backup_key;

    #[test]
    fn backup_keys_preserve_existing_ascii_names_and_distinguish_unicode() {
        assert_eq!(backup_key("Some Test"), "some_test");
        assert_ne!(backup_key("雷电将军"), backup_key("测试角色"));
    }
}
