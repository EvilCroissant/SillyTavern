use crate::accounts::Profile;

use std::{
    fs::{self, File},
    io::{self, Write},
    path::PathBuf,
    time::{Duration, Instant, SystemTime},
};

use axum::{
    Json, Router,
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};

use crate::{ApiResult, App, AppState, catalog, storage};

#[derive(Default)]
pub struct Autosave {
    last: Option<Instant>,
    pending: Option<tokio::task::AbortHandle>,
}

impl Drop for Autosave {
    fn drop(&mut self) {
        if let Some(job) = self.pending.take() {
            job.abort();
        }
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/settings/get-snapshots", post(list))
        .route("/api/settings/load-snapshot", post(load))
        .route("/api/settings/make-snapshot", post(create))
        .route("/api/settings/restore-snapshot", post(restore))
}

// Call while holding the mutation lock so a snapshot reflects a completed save.
pub fn schedule_autosave(app: &AppState, runtime: &tokio::runtime::Handle) -> ApiResult<()> {
    const INTERVAL: Duration = Duration::from_secs(600);
    let mut state = app
        .user_data
        .settings_autosave
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let remaining = state.last.map_or(Duration::ZERO, |last| {
        INTERVAL.saturating_sub(last.elapsed())
    });
    if remaining.is_zero() {
        if let Some(job) = state.pending.take() {
            job.abort();
        }
        state.last = Some(Instant::now());
        return make(app, true);
    }
    if state.pending.is_none() {
        let app = app.downgrade();
        let scheduled_after = state.last;
        let job = runtime.spawn(async move {
            tokio::time::sleep(remaining).await;
            if let Some(app) = app.upgrade()
                && let Err(error) = storage::blocking(move || {
                    let _writes = app.user_data.writes.blocking_lock();
                    let mut state = app
                        .user_data
                        .settings_autosave
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    if state.last == scheduled_after && state.pending.take().is_some() {
                        state.last = Some(Instant::now());
                        make(&app, true)?;
                    }
                    Ok(())
                })
                .await
            {
                eprintln!("Could not back up settings: {}", error.1);
            }
        });
        state.pending = Some(job.abort_handle());
    }
    Ok(())
}

fn prefix(app: &App) -> String {
    format!("settings_{}_", app.user_data.handle)
}

struct Snapshot {
    name: String,
    path: PathBuf,
    stat: fs::Metadata,
}

fn snapshots(app: &App) -> ApiResult<Vec<Snapshot>> {
    let directory = storage::path(&app.user_data.profile, &["backups"])?;
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let prefix = prefix(app);
    let mut snapshots = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.starts_with(&prefix) || !entry.file_type()?.is_file() {
            continue;
        }
        let path = storage::path(&directory, &[&name])?;
        match fs::metadata(&path) {
            Ok(stat) => snapshots.push(Snapshot { name, path, stat }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    snapshots.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Ok(snapshots)
}

pub fn make(app: &App, prevent_duplicates: bool) -> ApiResult<()> {
    let source = storage::path(&app.user_data.profile, &["settings.json"])?;
    let mut current = match File::open(&source) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if prevent_duplicates {
        let directory = storage::path(&app.user_data.profile, &["backups"])?;
        let prefix = prefix(app);
        let latest = fs::read_dir(&directory)?
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| name.starts_with(&prefix))
            .max();
        if let Some(name) = latest
            && let Ok(path) = storage::safe_path(&directory, &[&name])
            && let Ok(stat) = fs::metadata(&path)
            && stat.len() == current.metadata()?.len()
            && fs::read(&path)? == fs::read(&source)?
        {
            return Ok(());
        }
    }
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let name = format!("{}{stamp}.json", prefix(app));
    let target = storage::path(&app.user_data.profile, &["backups", &name])?;
    storage::atomic_write(&target, |writer| io::copy(&mut current, writer).map(|_| ()))?;
    let limit = catalog::config_json(&app.config, "backups.common.numberOfBackups", json!(50));
    let limit = limit
        .as_f64()
        .or_else(|| limit.as_str()?.parse().ok())
        .unwrap_or(50.0)
        .max(0.0) as usize;
    let mut backups = snapshots(app)?;
    if backups.len() > limit {
        backups.sort_by_key(|backup| backup.stat.modified().unwrap_or(SystemTime::UNIX_EPOCH));
        let excess = backups.len() - limit;
        for backup in backups.into_iter().take(excess) {
            fs::remove_file(backup.path)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn date(stat: &fs::Metadata) -> f64 {
    use std::os::unix::fs::MetadataExt;
    stat.ctime() as f64 * 1000.0 + stat.ctime_nsec() as f64 / 1_000_000.0
}

#[cfg(not(unix))]
fn date(stat: &fs::Metadata) -> f64 {
    storage::millis(
        stat.created()
            .or_else(|_| stat.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH),
    ) as f64
}

async fn list(Profile(app): Profile) -> ApiResult<Json<Value>> {
    storage::blocking(move || {
        let records = snapshots(&app)?.into_iter().map(|item| {
            json!({ "date": date(&item.stat), "name": item.name, "size": item.stat.len() })
        }).collect::<Vec<_>>();
        Ok(Json(json!(records)))
    })
    .await
}

async fn create(Profile(app): Profile) -> ApiResult<StatusCode> {
    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        make(&app, false)?;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

async fn load(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Response> {
    snapshot_file(app, body, false).await
}

async fn restore(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Response> {
    snapshot_file(app, body, true).await
}

async fn snapshot_file(app: AppState, body: Value, restore: bool) -> ApiResult<Response> {
    storage::blocking(move || {
        let name = body["name"].as_str().unwrap_or_default();
        if name.contains(['/', '\\', '\0']) {
            return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
        }
        if !name.starts_with(&prefix(&app)) {
            return Ok((
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Invalid snapshot name" })),
            )
                .into_response());
        }
        let path = storage::path(&app.user_data.profile, &["backups", name])?;
        let _lock = restore.then(|| app.user_data.writes.blocking_lock());
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok((StatusCode::NOT_FOUND, "Not Found").into_response());
            }
            Err(_) => {
                return Ok(
                    (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
                );
            }
        };
        let text = String::from_utf8_lossy(&bytes);
        if !restore {
            return Ok(Html(text.into_owned()).into_response());
        }
        let content = text.strip_prefix('\u{feff}').unwrap_or(&text);
        if !matches!(serde_json::from_str::<Value>(content), Ok(Value::Object(_))) {
            return Ok((
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"The snapshot is not a valid settings file."})),
            )
                .into_response());
        }
        let settings = storage::path(&app.user_data.profile, &["settings.json"])?;
        storage::atomic_write(&settings, |writer| writer.write_all(content.as_bytes()))?;
        Ok(StatusCode::NO_CONTENT.into_response())
    })
    .await
}
