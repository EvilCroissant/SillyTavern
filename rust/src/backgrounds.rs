use std::fs;

use axum::{
    Json, Router,
    extract::{Multipart, multipart::MultipartRejection},
    http::{HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::post,
};
use serde_json::{Map, Value, json};

use crate::{
    ApiResult, AppState, accounts::Profile, catalog, image_metadata, model_compat::status, storage,
    thumbnails,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/backgrounds/all", post(all))
        .route("/api/backgrounds/folders", post(folders))
        .route("/api/backgrounds/delete", post(delete))
        .route("/api/backgrounds/rename", post(rename))
        .route("/api/backgrounds/upload", post(upload))
}

async fn all(Profile(app): Profile) -> ApiResult<Json<Value>> {
    storage::blocking(move || {
        let directory = storage::path(&app.user_data.profile, &["backgrounds"])?;
        let mut filenames = Vec::new();
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let filename = entry.file_name().to_string_lossy().into_owned();
            if mime_guess::from_path(&filename)
                .first_raw()
                .is_some_and(|mime| mime.starts_with("image/"))
            {
                filenames.push(filename);
            }
        }
        filenames.sort_by_cached_key(|filename| filename.to_lowercase());

        let relative_paths = filenames
            .iter()
            .map(|filename| format!("backgrounds/{filename}"))
            .collect::<Vec<_>>();
        let _lock = app.user_data.writes.blocking_lock();
        let metadata = image_metadata::get_or_generate_locked(&app, &relative_paths, "bg")?;
        let mut images = Vec::with_capacity(filenames.len());
        for filename in filenames {
            let relative = format!("backgrounds/{filename}");
            let metadata = metadata.get(&relative).cloned().unwrap_or_default();
            images.push(json!({
                "filename": filename,
                "isAnimated": metadata["isAnimated"].as_bool().unwrap_or(false),
            }));
        }

        let dimensions =
            catalog::config_json(&app.config, "thumbnails.dimensions.bg", json!([160, 90]));
        let width = dimensions[0].as_f64().unwrap_or(160.0);
        let height = dimensions[1].as_f64().unwrap_or(90.0);
        Ok(Json(json!({
            "images": images,
            "config": { "width": width, "height": height },
        })))
    })
    .await
}

async fn folders(Profile(app): Profile) -> ApiResult<Json<Value>> {
    storage::blocking(move || {
        let mut index = image_metadata::read_index(&app)?;
        image_metadata::ensure_index(&mut index);
        let mut image_folder_map = Map::new();
        if let Some(images) = index["images"].as_object() {
            for (relative, metadata) in images {
                if let Some(ids) = metadata["folderIds"]
                    .as_array()
                    .filter(|ids| !ids.is_empty())
                {
                    let filename = relative.rsplit(['/', '\\']).next().unwrap_or(relative);
                    image_folder_map.insert(filename.to_owned(), json!(ids));
                }
            }
        }
        Ok(Json(json!({
            "folders": index["folders"].clone(),
            "imageFolderMap": image_folder_map,
        })))
    })
    .await
}

async fn delete(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status_response(StatusCode::BAD_REQUEST);
    };
    let Some(name) = body.get("bg").and_then(Value::as_str) else {
        return status_response(StatusCode::BAD_REQUEST);
    };
    if name.contains(['/', '\0']) {
        return status_response(StatusCode::BAD_REQUEST);
    }
    let filename = storage::sanitize_filename(name);
    if filename != name {
        return status_response(StatusCode::FORBIDDEN);
    }

    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let file = storage::path(&app.user_data.profile, &["backgrounds", &filename])?;
        if !file.exists() {
            return Ok(status_response(StatusCode::BAD_REQUEST));
        }
        fs::remove_file(&file)?;
        thumbnails::invalidate(&app, "bg", &filename)?;
        if image_metadata::remove(&app, &format!("backgrounds/{filename}")).is_err() {
            eprintln!("[Backgrounds] Failed to remove metadata");
        }
        Ok(Html("ok").into_response())
    })
    .await
    .unwrap_or_else(|_| status_response(StatusCode::INTERNAL_SERVER_ERROR))
}

async fn rename(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status_response(StatusCode::BAD_REQUEST);
    };
    let old_name = storage::string_coercion(body.get("old_bg"));
    let new_name = storage::string_coercion(body.get("new_bg"));
    let old_filename = storage::sanitize_filename(&old_name);
    let new_filename = storage::sanitize_filename(&new_name);

    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let old_file = storage::path(&app.user_data.profile, &["backgrounds", &old_filename])?;
        let new_file = storage::path(&app.user_data.profile, &["backgrounds", &new_filename])?;
        if !old_file.exists() {
            return Ok(status_response(StatusCode::BAD_REQUEST));
        }
        if new_file.exists() {
            return Ok(status_response(StatusCode::BAD_REQUEST));
        }
        fs::copy(&old_file, &new_file)?;
        fs::remove_file(&old_file)?;
        thumbnails::invalidate(&app, "bg", &old_name)?;
        if image_metadata::rename(
            &app,
            &format!("backgrounds/{old_name}"),
            &format!("backgrounds/{new_name}"),
            &old_filename,
            &new_filename,
        )
        .is_err()
        {
            eprintln!("[Backgrounds] Failed to rename metadata");
        }
        Ok(Html("ok").into_response())
    })
    .await
    .unwrap_or_else(|_| status_response(StatusCode::INTERNAL_SERVER_ERROR))
}

async fn upload(Profile(app): Profile, parts: Result<Multipart, MultipartRejection>) -> Response {
    let Ok(mut parts) = parts else {
        return status_response(StatusCode::BAD_REQUEST);
    };
    let mut uploaded = None;
    loop {
        let field = match parts.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(error) => {
                eprintln!("[Backgrounds] Failed to read uploaded file: {error}");
                return status_response(StatusCode::BAD_REQUEST);
            }
        };
        if field.name() == Some("avatar") && field.file_name().is_some() && uploaded.is_none() {
            let filename = storage::sanitize_filename(field.file_name().unwrap_or_default());
            let bytes = match field.bytes().await {
                Ok(bytes) => bytes,
                Err(error) => {
                    eprintln!("[Backgrounds] Failed to read uploaded file: {error}");
                    return status_response(StatusCode::BAD_REQUEST);
                }
            };
            uploaded = Some((filename, bytes.to_vec()));
        }
    }
    let Some((filename, bytes)) = uploaded else {
        return status_response(StatusCode::BAD_REQUEST);
    };

    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let destination = storage::path(&app.user_data.profile, &["backgrounds", &filename])?;
        fs::write(&destination, &bytes)?;
        thumbnails::invalidate(&app, "bg", &filename)?;
        let relative = format!("backgrounds/{filename}");
        if image_metadata::get_or_generate_locked(&app, &[relative], "bg").is_err() {
            eprintln!("[Backgrounds] Failed to generate metadata for upload");
        }
        let mut response = filename.into_response();
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
        Ok(response)
    })
    .await
    .unwrap_or_else(|_| status_response(StatusCode::INTERNAL_SERVER_ERROR))
}

fn status_response(code: StatusCode) -> Response {
    status(code)
}
