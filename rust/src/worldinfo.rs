use crate::accounts::Profile;

use std::{
    fs::{self, File},
    io::{self, BufReader, Write},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use axum::{
    Json, Router,
    extract::{Multipart, Query},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{ApiError, ApiResult, App, AppState, js_locale, storage};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/worldinfo/list", post(list))
        .route("/api/worldinfo/get", get(get_query).post(get_body))
        .route("/api/worldinfo/edit", post(edit))
        .route("/api/worldinfo/delete", post(delete))
        .route("/api/worldinfo/import", post(import))
}

fn world_dir(app: &App) -> ApiResult<PathBuf> {
    storage::path(&app.user_data.profile, &["worlds"])
}

fn world_files(app: &App) -> ApiResult<Vec<(String, PathBuf)>> {
    let dir = world_dir(app)?;
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let filename = entry.file_name();
        let file = Path::new(&filename);
        if file
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            && let Some(stem) = file.file_stem().and_then(|stem| stem.to_str())
        {
            files.push((stem.to_owned(), entry.path()));
        }
    }
    files.sort_by(|a, b| {
        js_locale::compare(
            a.1.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default(),
            b.1.file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default(),
        )
    });
    Ok(files)
}

pub fn names(app: &App) -> ApiResult<Vec<String>> {
    Ok(world_files(app)?
        .into_iter()
        .map(|(name, _)| name)
        .collect())
}

async fn list(Profile(app): Profile, body: Option<Json<Value>>) -> ApiResult<Response> {
    storage::blocking(move || {
        if body.is_some_and(|Json(body)| body["namesOnly"] == true) {
            return Ok(Json(names(&app)?).into_response());
        }
        let mut records = Vec::new();
        for (id, file) in world_files(&app)? {
            let Ok(content) = fs::read_to_string(file) else {
                continue;
            };
            let data: Value = serde_json::from_str(&content).unwrap_or_default();
            let name = if storage::truthy(&data["name"]) {
                data["name"].clone()
            } else {
                json!(id)
            };
            let extensions = match &data["extensions"] {
                value @ (Value::Object(_) | Value::Array(_)) => value.clone(),
                _ => json!({}),
            };
            records.push(json!({ "file_id": id, "name": name, "extensions": extensions }));
        }
        Ok(Json(records).into_response())
    })
    .await
}

fn path(app: &App, name: &str) -> ApiResult<PathBuf> {
    storage::path(
        &world_dir(app)?,
        &[&storage::sanitize_filename(&format!("{name}.json"))],
    )
}

fn bad(message: &'static str) -> Response {
    if message == "Bad Request" {
        (StatusCode::BAD_REQUEST, message).into_response()
    } else {
        (StatusCode::BAD_REQUEST, axum::response::Html(message)).into_response()
    }
}

#[derive(Deserialize)]
struct WorldQuery {
    name: Option<String>,
}

async fn get_query(
    Profile(app): Profile,
    query: Result<Query<WorldQuery>, axum::extract::rejection::QueryRejection>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let Some(name) = query
        .ok()
        .and_then(|Query(query)| query.name)
        .filter(|name| !name.is_empty())
    else {
        return Ok(bad("Bad Request"));
    };
    storage::blocking(move || {
        let path = path(&app, &name)?;
        let (mut response, cache_control, etag) = match File::open(&path) {
            Ok(file) => {
                let etag = file_etag(&path, &file.metadata()?);
                let response = if fresh(&headers, &etag) {
                    StatusCode::NOT_MODIFIED.into_response()
                } else {
                    let Ok(data) = serde_json::from_reader::<_, Value>(BufReader::new(file)) else {
                        return Ok((
                            StatusCode::INTERNAL_SERVER_ERROR,
                            [
                                (header::CACHE_CONTROL, "no-store"),
                                (header::VARY, "Cookie, Authorization"),
                            ],
                            "Internal Server Error",
                        )
                            .into_response());
                    };
                    Json(data).into_response()
                };
                (response, "private, no-cache", Some(etag))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (
                Json(json!({ "entries": {} })).into_response(),
                "no-store",
                None,
            ),
            Err(error) => return Err(ApiError::internal(error)),
        };
        let response_headers = response.headers_mut();
        response_headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(cache_control),
        );
        response_headers.insert(
            header::VARY,
            HeaderValue::from_static("Cookie, Authorization"),
        );
        if let Some(etag) = etag {
            response_headers.insert(header::ETAG, etag.parse().map_err(ApiError::internal)?);
        }
        Ok(response)
    })
    .await
}

fn file_etag(path: &Path, stat: &fs::Metadata) -> String {
    let modified = stat
        .modified()
        .ok()
        .and_then(|date| date.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos());
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        let changed = i128::from(stat.ctime()) * 1_000_000_000 + i128::from(stat.ctime_nsec());
        format!(
            "{}:{}:{}:{modified}:{changed}",
            stat.dev(),
            stat.ino(),
            stat.len()
        )
    };
    #[cfg(not(unix))]
    let identity = format!("{}:{modified}:{:?}", stat.len(), stat.created());
    let hash = storage::sha256_hex(format!("{}:{identity}", path.display()).as_bytes());
    format!("W/\"{hash}\"")
}

fn fresh(headers: &HeaderMap, etag: &str) -> bool {
    if headers
        .get(header::CACHE_CONTROL)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.split(',').any(|part| part.trim() == "no-cache"))
    {
        return false;
    }
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',').map(str::trim))
        .any(|tag| tag == "*" || tag == etag || tag == etag.trim_start_matches("W/"))
}

async fn get_body(Profile(app): Profile, body: Option<Json<Value>>) -> ApiResult<Response> {
    let Some(Json(body)) = body.filter(|body| storage::truthy(&body["name"])) else {
        return Ok(bad("Bad Request"));
    };
    storage::blocking(move || {
        let file = path(&app, &storage::string_coercion(body.get("name")))?;
        match storage::read_json::<Value>(&file) {
            Ok(data) => Ok(Json(data).into_response()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Ok(Json(json!({ "entries": {} })).into_response())
            }
            Err(_) => {
                Ok((StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response())
            }
        }
    })
    .await
}

async fn edit(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Response> {
    if !storage::truthy(&body["name"]) {
        return Ok(bad("World file must have a name"));
    }
    let data = &body["data"];
    if data.get("entries").is_none() {
        return Ok(bad("Is not a valid world info file"));
    }
    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let file = path(&app, &storage::string_coercion(body.get("name")))?;
        storage::write_pretty_json(&file, &body["data"])?;
        Ok(Json(json!({ "ok": true })).into_response())
    })
    .await
}

async fn delete(Profile(app): Profile, body: Option<Json<Value>>) -> ApiResult<Response> {
    let Some(Json(body)) = body.filter(|body| storage::truthy(&body["name"])) else {
        return Ok(bad("Bad Request"));
    };
    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        if fs::remove_file(path(&app, &storage::string_coercion(body.get("name")))?).is_err() {
            return Ok((StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response());
        }
        Ok((StatusCode::OK, "OK").into_response())
    })
    .await
}

async fn import(Profile(app): Profile, mut parts: Multipart) -> ApiResult<Response> {
    let mut upload = None;
    let mut converted = None;
    while let Some(part) = parts.next_field().await.map_err(ApiError::internal)? {
        match (part.name(), part.file_name()) {
            (Some("avatar"), Some(filename)) if upload.is_none() => {
                let filename = storage::sanitize_filename(filename);
                let bytes = part.bytes().await.map_err(ApiError::internal)?;
                upload = Some((filename, bytes));
            }
            (Some("convertedData"), None) => {
                converted = Some(part.bytes().await.map_err(ApiError::internal)?);
            }
            (_, Some(_)) => return Ok(bad("Bad Request")),
            _ => {}
        }
    }
    let Some((filename, uploaded)) = upload else {
        return Ok(bad("Bad Request"));
    };
    let Some(name) = Path::new(&filename)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::to_owned)
    else {
        return Ok(bad("World file must have a name"));
    };
    let contents = converted
        .filter(|bytes| !bytes.is_empty())
        .unwrap_or(uploaded);
    storage::blocking(move || {
        if !serde_json::from_slice::<Value>(&contents)
            .is_ok_and(|data| data.get("entries").is_some())
        {
            return Ok(bad("Is not a valid world info file"));
        }
        let _lock = app.user_data.writes.blocking_lock();
        let file = storage::path(&world_dir(&app)?, &[&format!("{name}.json")])?;
        storage::atomic_write(&file, |writer| writer.write_all(&contents))?;
        Ok(Json(json!({ "name": name })).into_response())
    })
    .await
}
