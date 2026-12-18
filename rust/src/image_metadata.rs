use std::{
    fs, io,
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use image::{ImageReader, imageops::FilterType};
use serde_json::{Map, Value, json};

use crate::{ApiResult, App, AppState, accounts::Profile, catalog, storage};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/image-metadata/folders/get", post(folders_get))
        .route("/api/image-metadata/folders/create", post(folders_create))
        .route(
            "/api/image-metadata/folders/set-thumbnails",
            post(folders_set_thumbnails),
        )
        .route("/api/image-metadata/folders/update", post(folders_update))
        .route("/api/image-metadata/folders/delete", post(folders_delete))
        .route("/api/image-metadata/folders/assign", post(folders_assign))
        .route(
            "/api/image-metadata/folders/unassign",
            post(folders_unassign),
        )
        .route("/api/image-metadata/all", post(all))
        .route("/api/image-metadata/cleanup", post(cleanup))
        .route("/api/image-metadata", post(get_metadata))
}

pub(crate) fn read_index(app: &App) -> ApiResult<Value> {
    catalog::read_image_index(app)
}

pub(crate) fn write_index(app: &App, index: &Value) -> ApiResult<()> {
    catalog::write_image_index(app, index)
}

pub(crate) fn remove(app: &App, relative: &str) -> ApiResult<()> {
    let mut index = read_index(app)?;
    ensure_index(&mut index);
    if index["images"]
        .as_object_mut()
        .is_some_and(|images| images.remove(relative).is_some())
    {
        let filename = Path::new(relative)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if let Some(folders) = index["folders"].as_array_mut() {
            for folder in folders {
                if folder["thumbnailFile"] == filename {
                    folder["thumbnailFile"] = json!("");
                }
            }
        }
        write_index(app, &index)?;
    }
    Ok(())
}

pub(crate) fn rename(
    app: &App,
    old_relative: &str,
    new_relative: &str,
    old_filename: &str,
    new_filename: &str,
) -> ApiResult<()> {
    let mut index = read_index(app)?;
    ensure_index(&mut index);
    let Some(metadata) = index["images"]
        .as_object_mut()
        .and_then(|images| images.remove(old_relative))
    else {
        return Ok(());
    };
    index["images"][new_relative] = metadata;
    if old_filename != new_filename
        && let Some(folders) = index["folders"].as_array_mut()
    {
        for folder in folders {
            if folder["thumbnailFile"] == old_filename {
                folder["thumbnailFile"] = json!(new_filename);
            }
        }
    }
    write_index(app, &index)?;
    Ok(())
}

pub(crate) fn ensure_index(index: &mut Value) {
    if !index.is_object() {
        *index = json!({ "version": 1, "images": {}, "folders": [] });
    }
    if !index["images"].is_object() {
        index["images"] = json!({});
    }
    if !index["folders"].is_array() {
        index["folders"] = json!([]);
    }
}

pub(crate) fn get_or_generate_locked(
    app: &App,
    relative_paths: &[String],
    kind: &str,
) -> ApiResult<Map<String, Value>> {
    let mut index = read_index(app)?;
    ensure_index(&mut index);
    let mut results = Map::new();
    let mut modified_index = false;

    for relative in relative_paths {
        let key = relative.clone();
        let Some(file) = profile_path(&app.user_data.profile, relative) else {
            continue;
        };
        let metadata = match fs::metadata(&file) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
        let modified_ms = modified
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64()
            * 1000.0;
        let cached = index["images"][&key].clone();
        if cached["mtime"].as_f64() == Some(modified_ms) {
            results.insert(relative.clone(), cached);
            continue;
        }

        match generate_metadata(app, &file, kind, modified, modified_ms, &cached) {
            Ok(value) => {
                index["images"][&key] = value.clone();
                results.insert(relative.clone(), value);
                modified_index = true;
            }
            Err(error) => {
                eprintln!("[ImageMetadata] Failed to generate metadata for {relative}: {error}")
            }
        }
    }

    if modified_index {
        write_index(app, &index)?;
    }
    Ok(results)
}

pub(crate) fn generate_metadata(
    app: &App,
    file: &Path,
    kind: &str,
    modified: SystemTime,
    modified_ms: f64,
    cached: &Value,
) -> io::Result<Value> {
    let bytes = fs::read(file)?;
    let dimensions = ImageReader::new(io::Cursor::new(&bytes))
        .with_guessed_format()?
        .into_dimensions()
        .map_err(io::Error::other)?;
    let extension = file
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let header = bytes.get(..bytes.len().min(200)).unwrap_or_default();
    let animated = match extension.as_str() {
        "gif" => true,
        "png" => header.windows(4).any(|chunk| chunk == b"acTL"),
        "webp" => {
            header.windows(4).any(|chunk| chunk == b"ANIM")
                || header.windows(4).any(|chunk| chunk == b"ANMF")
        }
        _ => false,
    };
    let dominant_color = if animated {
        "#808080".to_owned()
    } else {
        let image = image::load_from_memory(&bytes)
            .map_err(io::Error::other)?
            .resize_exact(1, 1, FilterType::Triangle)
            .to_rgba8();
        let pixel = image.get_pixel(0, 0).0;
        format!("#{:02x}{:02x}{:02x}", pixel[0], pixel[1], pixel[2])
    };
    let ratio = f64::from(dimensions.0) / f64::from(dimensions.1.max(1));
    let configured = catalog::config_json(
        &app.config,
        "thumbnails.dimensions",
        json!({ "bg": [160, 90], "avatar": [96, 144], "persona": [96, 144] }),
    );
    let thumbnail_dimensions = &configured[kind];
    let thumbnail_resolution = thumbnail_dimensions[0].as_f64().unwrap_or(0.0)
        * thumbnail_dimensions[1].as_f64().unwrap_or(0.0);
    let created = fs::metadata(file)
        .ok()
        .and_then(|metadata| metadata.created().ok())
        .filter(|created| {
            created
                .duration_since(UNIX_EPOCH)
                .is_ok_and(|age| !age.is_zero())
        })
        .unwrap_or(modified);
    let added_timestamp = created
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();

    Ok(json!({
        "hash": storage::sha256_hex(&bytes),
        "aspectRatio": (ratio * 10_000.0).round() / 10_000.0,
        "isAnimated": animated,
        "dominantColor": dominant_color,
        "folderIds": cached["folderIds"].as_array().cloned().unwrap_or_default(),
        "addedTimestamp": added_timestamp,
        "thumbnailResolution": thumbnail_resolution,
        "mtime": modified_ms,
    }))
}

async fn folders_get(Profile(app): Profile) -> Response {
    blocking_json(&app, |app| {
        let mut index = read_index(app)?;
        ensure_index(&mut index);
        Ok(Json(index["folders"].clone()).into_response())
    })
    .await
}

async fn folders_create(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    else {
        return json_error(StatusCode::BAD_REQUEST, "\"name\" is required.");
    };
    let name = name.trim().to_owned();
    blocking_json(&app, move |app| {
        let _lock = app.user_data.writes.blocking_lock();
        let mut index = read_index(app)?;
        ensure_index(&mut index);
        let folder = json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "name": name,
            "thumbnailFile": "",
        });
        index["folders"]
            .as_array_mut()
            .unwrap()
            .push(folder.clone());
        write_index(app, &index)?;
        Ok(Json(folder).into_response())
    })
    .await
}

async fn folders_set_thumbnails(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let Some(updates) = body["updates"].as_array() else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "\"updates\" must be an array of {id, thumbnailFile}.",
        );
    };
    if updates
        .iter()
        .any(|update| !storage::truthy(&update["id"]) || !update["thumbnailFile"].is_string())
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            "\"updates\" must be an array of {id, thumbnailFile}.",
        );
    }
    let updates = updates.clone();
    blocking_json(&app, move |app| {
        let _lock = app.user_data.writes.blocking_lock();
        let mut index = read_index(app)?;
        ensure_index(&mut index);
        for update in &updates {
            if let Some(folder) = index["folders"].as_array_mut().and_then(|folders| {
                folders
                    .iter_mut()
                    .find(|folder| folder["id"] == update["id"])
            }) {
                folder["thumbnailFile"] = update["thumbnailFile"].clone();
            }
        }
        write_index(app, &index)?;
        Ok(Json(json!({ "ok": true })).into_response())
    })
    .await
}

async fn folders_update(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error.");
    };
    let Some(id) = body
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return json_error(StatusCode::BAD_REQUEST, "\"id\" is required.");
    };
    let id = id.to_owned();
    let updates = body;
    blocking_json(&app, move |app| {
        let _lock = app.user_data.writes.blocking_lock();
        let mut index = read_index(app)?;
        ensure_index(&mut index);
        let Some(folder) = index["folders"]
            .as_array_mut()
            .and_then(|folders| folders.iter_mut().find(|folder| folder["id"] == id))
        else {
            return Ok(json_error(
                StatusCode::NOT_FOUND,
                &format!("Folder '{id}' not found."),
            ));
        };
        for field in ["name", "thumbnailFile"] {
            if let Some(value) = updates.get(field) {
                folder[field] = value.clone();
            }
        }
        let result = folder.clone();
        write_index(app, &index)?;
        Ok(Json(result).into_response())
    })
    .await
}

async fn folders_delete(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error.");
    };
    let Some(id) = body
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return json_error(StatusCode::BAD_REQUEST, "\"id\" is required.");
    };
    let id = id.to_owned();
    blocking_json(&app, move |app| {
        let _lock = app.user_data.writes.blocking_lock();
        let mut index = read_index(app)?;
        ensure_index(&mut index);
        let folders = index["folders"].as_array_mut().unwrap();
        let Some(position) = folders.iter().position(|folder| folder["id"] == id) else {
            return Ok(json_error(
                StatusCode::NOT_FOUND,
                &format!("Folder '{id}' not found."),
            ));
        };
        folders.remove(position);
        if let Some(images) = index["images"].as_object_mut() {
            for metadata in images.values_mut() {
                if let Some(ids) = metadata["folderIds"].as_array_mut()
                    && let Some(position) = ids.iter().position(|folder_id| folder_id == &json!(id))
                {
                    ids.remove(position);
                }
            }
        }
        write_index(app, &index)?;
        Ok(Json(json!({ "ok": true })).into_response())
    })
    .await
}

async fn folders_assign(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    update_assignments(&app, body, true).await
}

async fn folders_unassign(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    update_assignments(&app, body, false).await
}

async fn update_assignments(app: &AppState, body: Option<Json<Value>>, assign: bool) -> Response {
    let Some(Json(body)) = body else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error.");
    };
    let Some(id) = body
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return json_error(StatusCode::BAD_REQUEST, "\"id\" is required.");
    };
    let Some(paths) = body["paths"].as_array() else {
        return json_error(StatusCode::BAD_REQUEST, "\"paths\" array is required.");
    };
    let id = id.to_owned();
    let paths = paths.clone();
    let app = app.clone();
    blocking_json(&app, move |app| {
        let _lock = app.user_data.writes.blocking_lock();
        let mut index = read_index(app)?;
        ensure_index(&mut index);
        if assign
            && !index["folders"]
                .as_array()
                .is_some_and(|folders| folders.iter().any(|folder| folder["id"] == id))
        {
            return Ok(json_error(
                StatusCode::NOT_FOUND,
                &format!("Folder '{id}' not found."),
            ));
        }

        for path in &paths {
            let Some(path) = path.as_str() else {
                return Ok(json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal server error.",
                ));
            };
            let normalized = normalize_posix(path);
            let key = if assign {
                let Some(relative) = normalized.strip_prefix("backgrounds/") else {
                    return Ok(json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Internal server error.",
                    ));
                };
                if relative.split('/').any(|segment| segment == "..") {
                    return Ok(json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Internal server error.",
                    ));
                }
                let file = storage::safe_path(&app.user_data.profile, &["backgrounds", relative])?;
                if !file.try_exists()? {
                    eprintln!("[ImageMetadata] Skipping missing background file: '{path}'");
                    continue;
                }
                normalized
            } else {
                path.to_owned()
            };
            let metadata = &mut index["images"][&key];
            if !metadata.is_object() {
                *metadata = json!({ "folderIds": [] });
            }
            if !metadata["folderIds"].is_array() {
                metadata["folderIds"] = json!([]);
            }
            let ids = metadata["folderIds"].as_array_mut().unwrap();
            if assign {
                if !ids.contains(&json!(id)) {
                    ids.push(json!(id));
                }
            } else if let Some(position) = ids.iter().position(|folder_id| folder_id == &json!(id))
            {
                ids.remove(position);
            }
        }
        write_index(app, &index)?;
        Ok(Json(json!({ "ok": true })).into_response())
    })
    .await
}

async fn get_metadata(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error.");
    };
    let single = body.get("path").filter(|path| storage::truthy(path));
    let paths = body.get("paths").filter(|paths| storage::truthy(paths));
    if single.is_none() && paths.is_none() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Either \"path\" or \"paths\" is required.",
        );
    }
    let kind = body
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if single.is_some() && paths.is_none() {
        let relative = storage::string_coercion(single);
        let Some(file) = profile_path(&app.user_data.profile, &relative) else {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error.");
        };
        if !file.exists() {
            return json_error(StatusCode::NOT_FOUND, "File not found.");
        }
        let relative_paths = vec![relative.clone()];
        return blocking_json(&app, move |app| {
            let _lock = app.user_data.writes.blocking_lock();
            let results = get_or_generate_locked(app, &relative_paths, &kind)?;
            match results.get(&relative) {
                Some(metadata) => Ok(Json(metadata.clone()).into_response()),
                None => Ok(json_error(
                    StatusCode::NOT_FOUND,
                    "Could not generate metadata for file.",
                )),
            }
        })
        .await;
    }
    let Some(paths) = paths.and_then(Value::as_array) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid request format.");
    };
    let mut results = Map::new();
    let mut valid = Vec::new();
    for path in paths {
        let relative = storage::string_coercion(Some(path));
        match normalize_relative(&relative) {
            Some(_) => valid.push(relative),
            None => {
                results.insert(
                    relative.clone(),
                    json!({ "error": format!("Path \"{relative}\" is outside the user data directory.") }),
                );
            }
        }
    }
    blocking_json(&app, move |app| {
        let _lock = app.user_data.writes.blocking_lock();
        let metadata = get_or_generate_locked(app, &valid, &kind)?;
        for relative in &valid {
            if let Some(value) = metadata.get(relative) {
                results.insert(relative.clone(), value.clone());
            } else {
                results.insert(
                    relative.clone(),
                    json!({ "error": "File not found or could not process." }),
                );
            }
        }
        Ok(Json(results).into_response())
    })
    .await
}

async fn all(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let prefix = body
        .get("prefix")
        .filter(|value| storage::truthy(value))
        .map(|value| storage::string_coercion(Some(value)))
        .unwrap_or_default();
    blocking_json(&app, move |app| {
        let mut index = read_index(app)?;
        ensure_index(&mut index);
        if !prefix.is_empty() {
            let mut images = Map::new();
            if let Some(entries) = index["images"].as_object() {
                for (path, value) in entries {
                    if path.starts_with(&prefix) {
                        images.insert(path.clone(), value.clone());
                    }
                }
            }
            return Ok(
                Json(json!({ "version": index["version"], "images": images })).into_response(),
            );
        }
        Ok(Json(index).into_response())
    })
    .await
}

async fn cleanup(Profile(app): Profile) -> Response {
    blocking_json(&app, |app| {
        let _lock = app.user_data.writes.blocking_lock();
        let mut index = read_index(app)?;
        ensure_index(&mut index);
        let paths = index["images"]
            .as_object()
            .map(|images| images.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        let mut removed = Vec::new();
        for relative in paths {
            let Some(file) = profile_path(&app.user_data.profile, &relative) else {
                removed.push(relative.clone());
                index["images"].as_object_mut().unwrap().remove(&relative);
                continue;
            };
            if !file.exists() {
                removed.push(relative.clone());
                index["images"].as_object_mut().unwrap().remove(&relative);
            }
        }
        if !removed.is_empty() {
            write_index(app, &index)?;
        }
        Ok(Json(json!({ "removed": removed, "count": removed.len() })).into_response())
    })
    .await
}

async fn blocking_json(
    app: &AppState,
    task: impl FnOnce(&App) -> ApiResult<Response> + Send + 'static,
) -> Response {
    let app = app.clone();
    storage::blocking(move || task(&app))
        .await
        .unwrap_or_else(|_| json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error."))
}

fn json_error(status: StatusCode, error: &str) -> Response {
    (status, Json(json!({ "error": error }))).into_response()
}

fn profile_path(profile: &Path, relative: &str) -> Option<PathBuf> {
    let parts = normalize_relative(relative)?;
    let components = parts.iter().map(String::as_str).collect::<Vec<_>>();
    storage::safe_path(profile, &components).ok()
}

fn normalize_relative(relative: &str) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    for component in Path::new(relative).components() {
        match component {
            Component::Prefix(_) | Component::RootDir => return None,
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::Normal(part) => parts.push(part.to_str()?.to_owned()),
        }
    }
    Some(parts)
}

fn normalize_posix(relative: &str) -> String {
    let absolute = relative.starts_with('/');
    let mut parts = Vec::new();
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|part| part != "..") => {
                parts.pop();
            }
            ".." if !absolute => parts.push("..".to_owned()),
            ".." => {}
            name => parts.push(name.to_owned()),
        }
    }
    let path = parts.join("/");
    if absolute {
        format!("/{path}")
    } else if path.is_empty() {
        ".".to_owned()
    } else {
        path
    }
}
