use std::{fs, time::SystemTime};

use axum::{
    Json, Router,
    extract::{OriginalUri, Request},
    http::{HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::post,
};
use regex::RegexBuilder;
use serde_json::{Value, json};

use crate::{ApiError, AppState, accounts::Profile, catalog, characters, storage};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/avatars/delete", post(delete))
        .route("/api/avatars/upload", post(upload))
}

fn status(code: StatusCode) -> Response {
    (code, code.canonical_reason().unwrap_or_default()).into_response()
}

fn upload_error() -> Response {
    (StatusCode::BAD_REQUEST, Html("Is not a valid image")).into_response()
}

fn cache_bust(app: &crate::App, user_agent: &str) -> Option<HeaderValue> {
    if !catalog::config_bool(&app.config, "cacheBuster.enabled", false) {
        return None;
    }
    let pattern = catalog::config_text(&app.config, "cacheBuster.userAgentPattern")?;
    if !RegexBuilder::new(&pattern)
        .case_insensitive(true)
        .build()
        .ok()?
        .is_match(user_agent)
    {
        return None;
    }
    Some(HeaderValue::from_static("\"cache\""))
}

async fn delete(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let Some(avatar) = body.get("avatar") else {
        eprintln!("Avatar deletion failed: missing avatar filename");
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let Some(avatar) = avatar.as_str() else {
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    };
    if avatar.contains(['/', '\0']) {
        return status(StatusCode::BAD_REQUEST);
    }
    if avatar != storage::sanitize_filename(avatar) {
        return status(StatusCode::FORBIDDEN);
    }

    let profile = app.user_data.profile.clone();
    let avatar = avatar.to_owned();
    let result = storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let file = storage::path(&profile, &["User Avatars", &avatar])?;
        if !file.exists() {
            return Err(ApiError(StatusCode::NOT_FOUND, "Not found"));
        }
        fs::remove_file(file)?;
        let thumbnail = storage::path(&profile, &["thumbnails", "persona", &avatar])?;
        if thumbnail.exists() {
            fs::remove_file(thumbnail)?;
        }
        Ok(())
    })
    .await;
    match result {
        Ok(()) => Json(json!({"result": "ok"})).into_response(),
        Err(error) => status(error.0),
    }
}

async fn upload(
    Profile(app): Profile,
    OriginalUri(uri): OriginalUri,
    request: Request,
) -> Response {
    let user_agent = request
        .headers()
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let Ok((form, Some(image))) = characters::character_form(request, &app).await else {
        return status(StatusCode::BAD_REQUEST);
    };
    if form
        .get("overwrite_name")
        .and_then(Value::as_str)
        .is_some_and(|name| name.contains(['/', '\0']))
    {
        return status(StatusCode::BAD_REQUEST);
    }
    let overwrite = form
        .get("overwrite_name")
        .filter(|value| storage::truthy(value))
        .map(|value| storage::sanitize_filename(&storage::string_coercion(Some(value))));
    let is_overwrite = overwrite.is_some();
    let filename = overwrite
        .clone()
        .unwrap_or_else(|| format!("{}.png", storage::millis(SystemTime::now())));
    let crop = characters::crop_query(&uri);
    let png =
        tokio::task::spawn_blocking(move || characters::image_png(&image, crop.as_ref())).await;
    let Ok(Ok(png)) = png else {
        return upload_error();
    };
    let cache_bust_header = if is_overwrite {
        cache_bust(&app, &user_agent)
    } else {
        None
    };
    let profile = app.user_data.profile.clone();
    let file_name = filename.clone();
    let result = storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let file = storage::path(&profile, &["User Avatars", &file_name])?;
        if is_overwrite {
            let thumbnail = storage::path(&profile, &["thumbnails", "persona", &file_name])?;
            if thumbnail.exists() {
                fs::remove_file(thumbnail)?;
            }
        }
        storage::atomic_write(&file, |writer| std::io::Write::write_all(writer, &png))?;
        Ok::<_, ApiError>(())
    })
    .await;
    if let Err(error) = result {
        eprintln!("Error uploading user avatar: {}", error.1);
        return upload_error();
    }

    let response = Json(json!({"path": filename})).into_response();
    if let Some(value) = cache_bust_header {
        let mut response = response;
        response.headers_mut().insert("clear-site-data", value);
        return response;
    }
    response
}
