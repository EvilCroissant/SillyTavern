use std::{
    fs,
    io::{self, Cursor, Read, Write},
    path::{Path, PathBuf},
};

use axum::{
    Json, Router,
    extract::{Multipart, Query, multipart::MultipartRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use zip::ZipArchive;

use crate::{App, AppState, accounts::Profile, model_compat::status, storage};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/sprites/get", get(get_sprites))
        .route("/api/sprites/delete", post(delete_sprite))
        .route("/api/sprites/upload", post(upload_sprite))
        .route("/api/sprites/upload-zip", post(upload_pack))
}

#[derive(Deserialize)]
struct SpriteQuery {
    name: Option<String>,
}

async fn get_sprites(Profile(app): Profile, Query(query): Query<SpriteQuery>) -> Response {
    let name = query.name.unwrap_or_else(|| "undefined".to_owned());
    let Some(directory) = sprites_directory(&app, &name) else {
        return Json(Vec::<Value>::new()).into_response();
    };
    match storage::blocking(move || list_sprites(&directory, &app.user_data.profile)).await {
        Ok(sprites) => Json(sprites).into_response(),
        Err(error) => {
            eprintln!("{}", error.1);
            Json(Vec::<Value>::new()).into_response()
        }
    }
}

fn list_sprites(directory: &Path, profile: &Path) -> crate::ApiResult<Vec<Value>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let relative = directory
        .strip_prefix(profile)
        .map_err(crate::ApiError::internal)?;
    let relative = relative
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/");
    let mut sprites = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let filename = entry.file_name().to_string_lossy().into_owned();
        if !mime_guess::from_path(&filename)
            .first_raw()
            .is_some_and(|mime| mime.starts_with("image/"))
        {
            continue;
        }
        let modified = entry
            .metadata()?
            .modified()
            .unwrap_or(std::time::UNIX_EPOCH);
        let timestamp = chrono::DateTime::<chrono::Utc>::from(modified).format("%Y%m%d%H%M%S");
        let stem = Path::new(&filename)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_lowercase();
        let label = stem
            .char_indices()
            .skip(1)
            .find(|(_, ch)| matches!(ch, '-' | '.'))
            .map_or(&stem[..], |(index, _)| &stem[..index]);
        let path = format!("/{relative}/{filename}")
            .replace('#', "%23")
            .replace('?', "%3F");
        sprites.push((
            filename,
            json!({
                "label": label,
                "path": format!("{path}?t={timestamp}"),
            }),
        ));
    }
    sprites.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(sprites.into_iter().map(|(_, item)| item).collect())
}

async fn delete_sprite(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let label = body.get("label");
    let name = body
        .get("name")
        .map(|value| storage::string_coercion(Some(value)))
        .unwrap_or_else(|| "undefined".to_owned());
    let sprite_name = body
        .get("spriteName")
        .filter(|value| storage::truthy(value))
        .or(label);
    let Some(sprite_name) = sprite_name.filter(|value| storage::truthy(value)) else {
        return status(StatusCode::BAD_REQUEST);
    };
    if name.is_empty() {
        return status(StatusCode::BAD_REQUEST);
    }
    let sprite_name = storage::string_coercion(Some(sprite_name));
    let Some(directory) = sprites_directory(&app, &name) else {
        return status(StatusCode::NOT_FOUND);
    };

    match storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(StatusCode::NOT_FOUND);
            }
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_file()
                && Path::new(&entry.file_name())
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    == Some(&sprite_name)
            {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(StatusCode::OK)
    })
    .await
    {
        Ok(code) => status(code),
        Err(error) => {
            eprintln!("{}", error.1);
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn upload_sprite(
    Profile(app): Profile,
    parts: Result<Multipart, MultipartRejection>,
) -> Response {
    let Some(upload) = read_upload(parts).await else {
        return status(StatusCode::BAD_REQUEST);
    };
    let name = upload
        .fields
        .get("name")
        .cloned()
        .unwrap_or_else(|| "undefined".to_owned());
    let label = upload.fields.get("label").filter(|label| !label.is_empty());
    let Some(label) = label else {
        return status(StatusCode::BAD_REQUEST);
    };
    if name.is_empty() {
        return status(StatusCode::BAD_REQUEST);
    }
    let sprite_name = upload
        .fields
        .get("spriteName")
        .filter(|name| !name.is_empty())
        .cloned()
        .unwrap_or_else(|| label.to_owned());
    let Some(directory) = sprites_directory(&app, &name) else {
        return status(StatusCode::BAD_REQUEST);
    };
    let extension = Path::new(&upload.filename)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{extension}"))
        .unwrap_or_default();
    let filename = storage::sanitize_filename(&format!("{sprite_name}{extension}"));
    if filename.is_empty() {
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let profile = app.user_data.profile.clone();
    match storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        ensure_sprites_directory(&directory)?;
        let entries = fs::read_dir(&directory)?;
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_file()
                && Path::new(&entry.file_name())
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    == Some(&sprite_name)
            {
                fs::remove_file(entry.path())?;
            }
        }
        let destination = sprite_file_path(&profile, &directory, &filename)?;
        storage::atomic_write(&destination, |writer| writer.write_all(&upload.bytes))?;
        Ok(())
    })
    .await
    {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(error) => {
            eprintln!("{}", error.1);
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn upload_pack(
    Profile(app): Profile,
    parts: Result<Multipart, MultipartRejection>,
) -> Response {
    let Some(upload) = read_upload(parts).await else {
        return status(StatusCode::BAD_REQUEST);
    };
    let name = upload
        .fields
        .get("name")
        .cloned()
        .unwrap_or_else(|| "undefined".to_owned());
    if name.is_empty() {
        return status(StatusCode::BAD_REQUEST);
    }
    let Some(directory) = sprites_directory(&app, &name) else {
        return status(StatusCode::BAD_REQUEST);
    };
    let profile = app.user_data.profile.clone();
    match storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        ensure_sprites_directory(&directory)?;
        let images = image_entries(&upload.bytes)?;
        let mut count = 0usize;
        for (filename, bytes) in images {
            let filename = storage::sanitize_filename(&filename);
            if filename.is_empty() {
                continue;
            }
            let stem = Path::new(&filename)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or_default()
                .to_owned();
            let entries = fs::read_dir(&directory)?;
            if let Some(existing) = entries.filter_map(Result::ok).find(|entry| {
                entry.file_type().is_ok_and(|kind| kind.is_file())
                    && Path::new(&entry.file_name())
                        .file_stem()
                        .and_then(|name| name.to_str())
                        == Some(&stem)
            }) {
                fs::remove_file(existing.path())?;
            }
            let destination = sprite_file_path(&profile, &directory, &filename)?;
            storage::atomic_write(&destination, |writer| writer.write_all(&bytes))?;
            count += 1;
        }
        Ok(count)
    })
    .await
    {
        Ok(count) => Json(json!({ "ok": true, "count": count })).into_response(),
        Err(error) => {
            eprintln!("{}", error.1);
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

struct UploadedFile {
    filename: String,
    bytes: Vec<u8>,
    fields: std::collections::HashMap<String, String>,
}

async fn read_upload(parts: Result<Multipart, MultipartRejection>) -> Option<UploadedFile> {
    let mut parts = parts.ok()?;
    let mut fields = std::collections::HashMap::new();
    let mut upload = None;
    while let Some(field) = parts.next_field().await.ok()? {
        let Some(name) = field.name().map(str::to_owned) else {
            continue;
        };
        if name == "avatar" {
            if let Some(filename) = field.file_name().filter(|filename| !filename.is_empty()) {
                let filename = filename.to_owned();
                let bytes = field.bytes().await.ok()?.to_vec();
                upload = Some((filename, bytes));
            }
        } else {
            let value = field.text().await.ok()?;
            fields.insert(name, value);
        }
    }
    let (filename, bytes) = upload?;
    Some(UploadedFile {
        filename,
        bytes,
        fields,
    })
}

fn sprites_directory(app: &App, name: &str) -> Option<PathBuf> {
    let parts = if name.contains('/') {
        let mut segments = name.split('/');
        let character = storage::sanitize_filename(segments.next().unwrap_or_default());
        let subfolder = storage::sanitize_filename(segments.next().unwrap_or_default());
        if character.is_empty() || subfolder.is_empty() {
            return None;
        }
        vec!["characters".to_owned(), character, subfolder]
    } else {
        let character = storage::sanitize_filename(name);
        if character.is_empty() {
            return None;
        }
        vec!["characters".to_owned(), character]
    };
    let parts: Vec<_> = parts.iter().map(String::as_str).collect();
    storage::safe_path(&app.user_data.profile, &parts).ok()
}

fn ensure_sprites_directory(directory: &Path) -> io::Result<()> {
    if directory.exists() {
        if directory.is_dir() {
            return Ok(());
        }
        return Err(io::Error::other("Sprite path is not a directory"));
    }
    fs::create_dir_all(directory)
}

fn sprite_file_path(profile: &Path, directory: &Path, filename: &str) -> io::Result<PathBuf> {
    let relative = directory
        .strip_prefix(profile)
        .map_err(|_| io::Error::other("Sprite path is outside the user profile"))?;
    let mut components = relative
        .components()
        .map(|component| {
            component
                .as_os_str()
                .to_str()
                .ok_or_else(|| io::Error::other("Invalid sprite path encoding"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    components.push(filename);
    storage::safe_path(profile, &components)
}

fn image_entries(bytes: &[u8]) -> io::Result<Vec<(String, Vec<u8>)>> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(io::Error::other)?;
    let mut images = Vec::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(io::Error::other)?;
        let name = entry.name().map_err(io::Error::other)?.into_owned();
        if name.starts_with("__MACOSX")
            || !mime_guess::from_path(&name)
                .first_raw()
                .is_some_and(|mime| mime.starts_with("image/"))
            || entry.is_dir()
        {
            continue;
        }
        let filename = Path::new(&name)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        if filename.is_empty() {
            continue;
        }
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        images.push((filename, data));
    }
    Ok(images)
}
