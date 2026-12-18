use std::{
    cmp::Ordering,
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

use axum::{
    Json, Router,
    extract::Path as UrlPath,
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};

use crate::{AppState, accounts::Profile, files, model_compat::status, storage};

const MEDIA_EXTENSIONS: &[&str] = &[
    "bmp", "png", "jpg", "webp", "jpeg", "jfif", "gif", "mp4", "avi", "mov", "wmv", "flv", "webm",
    "3gp", "mkv", "mpg", "mp3", "wav", "ogg", "flac", "aac", "m4a", "aiff",
];
const MEDIA_IMAGE: i32 = 0b001;
const MEDIA_VIDEO: i32 = 0b010;
const MEDIA_AUDIO: i32 = 0b100;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/images/upload", post(upload))
        .route("/api/images/list", post(list))
        .route("/api/images/list/{folder}", post(list_folder))
        .route("/api/images/folders", post(folders))
        .route("/api/images/delete", post(delete))
}

fn json_error(code: StatusCode, message: &'static str) -> Response {
    (code, Json(json!({"error": message}))).into_response()
}

fn text_error(code: StatusCode, message: &'static str) -> Response {
    (code, Html(message)).into_response()
}

fn user_images(app: &crate::App) -> PathBuf {
    app.user_data.profile.join("user/images")
}

fn client_relative_url(root: &Path, file: &Path) -> Result<String, String> {
    let relative = file
        .strip_prefix(root)
        .map_err(|_| "Image path is outside the profile directory".to_owned())?;
    let relative = relative
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/");
    Ok(format!(
        "/{}",
        relative.replace('#', "%23").replace('?', "%3F")
    ))
}

fn remove_file_extension(filename: &str) -> &str {
    filename
        .rfind('.')
        .filter(|index| *index + 1 < filename.len())
        .map(|index| &filename[..index])
        .unwrap_or(filename)
}

async fn upload(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body.filter(|Json(body)| storage::truthy(body)) else {
        return json_error(StatusCode::BAD_REQUEST, "No data provided");
    };
    let image = body.get("image").filter(|value| storage::truthy(value));
    let Some(image) = image else {
        return json_error(StatusCode::BAD_REQUEST, "No image data provided");
    };
    let Some(image) = image.as_str() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save the image",
        );
    };
    let format = body["format"].as_str().unwrap_or_default();
    if !MEDIA_EXTENSIONS.contains(&format) {
        return json_error(StatusCode::BAD_REQUEST, "Invalid image format");
    }

    let raw_filename = body
        .get("filename")
        .filter(|value| storage::truthy(value))
        .map(|value| {
            format!(
                "{}.{}",
                remove_file_extension(&storage::string_coercion(Some(value))),
                format
            )
        })
        .unwrap_or_else(|| format!("{}.{}", storage::millis(SystemTime::now()), format));
    let filename = storage::sanitize_filename(&raw_filename);
    let root = user_images(&app);
    let mut directory_parts = Vec::new();
    if storage::truthy(&body["ch_name"]) {
        let Some(character) = body["ch_name"].as_str() else {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to save the image",
            );
        };
        let character = storage::sanitize_filename(character);
        if !character.is_empty() {
            directory_parts.push(character);
        }
    }
    let Some(file) = safe_child(
        &root,
        directory_parts
            .iter()
            .map(String::as_str)
            .chain([filename.as_str()]),
    ) else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save the image",
        );
    };
    let Some(parent) = file.parent() else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save the image",
        );
    };
    let result = async {
        tokio::fs::create_dir_all(parent).await?;
        let image = files::decode_base64(image).map_err(|error| std::io::Error::other(error.1))?;
        tokio::fs::write(&file, image).await
    }
    .await;
    if let Err(error) = result {
        eprintln!("{error}");
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save the image",
        );
    }
    match client_relative_url(&app.user_data.profile, &file) {
        Ok(path) => Json(json!({"path": path})).into_response(),
        Err(error) => {
            eprintln!("{error}");
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to save the image",
            )
        }
    }
}

async fn list(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    list_response(
        &app,
        None,
        body.map(|Json(body)| body).unwrap_or_else(|| json!({})),
    )
    .await
}

async fn list_folder(
    Profile(app): Profile,
    UrlPath(folder): UrlPath<String>,
    body: Option<Json<Value>>,
) -> Response {
    list_response(
        &app,
        Some(folder),
        body.map(|Json(body)| body).unwrap_or_else(|| json!({})),
    )
    .await
}

async fn list_response(app: &crate::App, route_folder: Option<String>, body: Value) -> Response {
    let body_folder = body.get("folder").filter(|value| storage::truthy(value));
    if route_folder.is_some() && body_folder.is_some() {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Folder specified in both URL and body",
        );
    }
    let folder = match route_folder {
        Some(folder) => folder,
        None => match body_folder {
            Some(Value::String(folder)) => folder.clone(),
            Some(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Unable to retrieve files",
                );
            }
            None => return json_error(StatusCode::BAD_REQUEST, "No folder specified"),
        },
    };
    let folder = storage::sanitize_filename(&folder);
    let Some(directory) = safe_child(&user_images(app), [folder.as_str()]) else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Unable to retrieve files",
        );
    };
    let media_type = body
        .get("type")
        .filter(|value| !value.is_null())
        .map_or(1, |value| js_int32(storage::number_coercion(Some(value))));
    let sort = body
        .get("sortField")
        .filter(|value| storage::truthy(value))
        .map(|value| storage::string_coercion(Some(value)))
        .unwrap_or_else(|| "date".to_owned());
    let order = body
        .get("sortOrder")
        .filter(|value| storage::truthy(value))
        .map(|value| storage::string_coercion(Some(value)))
        .unwrap_or_else(|| "asc".to_owned());
    let result = async {
        tokio::fs::create_dir_all(&directory).await?;
        image_files(&directory, &sort, media_type).await
    }
    .await;
    match result {
        Ok(mut images) => {
            if order == "desc" {
                images.reverse();
            }
            Json(images).into_response()
        }
        Err(error) => {
            eprintln!("{error}");
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Unable to retrieve files",
            )
        }
    }
}

async fn image_files(
    directory: &Path,
    sort: &str,
    media_type: i32,
) -> std::io::Result<Vec<String>> {
    let mut entries = tokio::fs::read_dir(directory).await?;
    let mut files = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        if !entry.file_type().await?.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !matches_media(&name, media_type) {
            continue;
        }
        let modified = entry.metadata().await?.modified().ok();
        files.push((name, modified));
    }
    match sort {
        "name" => files.sort_by(|left, right| {
            left.0
                .to_lowercase()
                .cmp(&right.0.to_lowercase())
                .then_with(|| left.0.cmp(&right.0))
        }),
        "date" => files.sort_by(|left, right| {
            modified_millis(left.1)
                .partial_cmp(&modified_millis(right.1))
                .unwrap_or(Ordering::Equal)
        }),
        _ => {}
    }
    Ok(files.into_iter().map(|(name, _)| name).collect())
}

fn matches_media(filename: &str, media_type: i32) -> bool {
    let Some(mime) = mime_guess::from_path(filename).first_raw() else {
        return false;
    };
    (media_type & MEDIA_IMAGE != 0 && mime.starts_with("image/"))
        || (media_type & MEDIA_VIDEO != 0 && mime.starts_with("video/"))
        || (media_type & MEDIA_AUDIO != 0 && mime.starts_with("audio/"))
}

fn modified_millis(time: Option<SystemTime>) -> f64 {
    time.and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0.0, |duration| duration.as_secs_f64() * 1000.0)
}

fn js_int32(number: f64) -> i32 {
    if !number.is_finite() || number == 0.0 {
        return 0;
    }
    let wrapped = number.trunc().rem_euclid(4_294_967_296.0) as u32;
    wrapped as i32
}

async fn folders(Profile(app): Profile) -> Response {
    let directory = user_images(&app);
    let result = async {
        tokio::fs::create_dir_all(&directory).await?;
        let mut entries = tokio::fs::read_dir(&directory).await?;
        let mut folders = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            if entry.file_type().await?.is_dir() {
                folders.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
        Ok::<_, std::io::Error>(folders)
    }
    .await;
    match result {
        Ok(folders) => Json(folders).into_response(),
        Err(error) => {
            eprintln!("{error}");
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Unable to retrieve folders",
            )
        }
    }
}

async fn delete(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    if !storage::truthy(&body["path"]) {
        return text_error(StatusCode::BAD_REQUEST, "No path specified");
    }
    let Some(input) = body["path"].as_str() else {
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let root = app.user_data.profile.clone();
    let user_images = user_images(&app);
    let mut target = joined_path(&root, input);
    if !target.starts_with(&user_images) {
        return text_error(StatusCode::BAD_REQUEST, "Invalid path");
    }
    if !tokio::fs::try_exists(&target).await.unwrap_or(false)
        && let Ok(decoded) = decode_uri_path(input)
    {
        let decoded = joined_path(&root, &decoded);
        if decoded.starts_with(&user_images) {
            target = decoded;
        }
    }
    if !tokio::fs::try_exists(&target).await.unwrap_or(false) {
        return text_error(StatusCode::NOT_FOUND, "File not found");
    }
    match tokio::fs::remove_file(target).await {
        Ok(()) => status(StatusCode::OK),
        Err(error) => {
            eprintln!("{error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

fn safe_child<'a>(root: &Path, components: impl IntoIterator<Item = &'a str>) -> Option<PathBuf> {
    let mut path = root.to_path_buf();
    for component in components
        .into_iter()
        .filter(|component| !component.is_empty())
    {
        if matches!(component, "." | "..") || component.contains(['/', '\\', '\0']) {
            return None;
        }
        path.push(component);
        if std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            return None;
        }
    }
    Some(path)
}

pub(crate) fn joined_path(root: &Path, input: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for component in Path::new(input).components() {
        match component {
            Component::Prefix(prefix) => path.push(prefix.as_os_str()),
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                path.pop();
            }
            Component::Normal(name) => path.push(name),
        }
    }
    path
}

pub(crate) fn decode_uri_path(input: &str) -> Result<String, ()> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'%' {
            decoded.push(bytes[index]);
            index += 1;
            continue;
        }
        let Some(digits) = bytes.get(index + 1..index + 3) else {
            return Err(());
        };
        let high = hex_digit(digits[0]).ok_or(())?;
        let low = hex_digit(digits[1]).ok_or(())?;
        decoded.push((high << 4) | low);
        index += 3;
    }
    String::from_utf8(decoded).map_err(|_| ())
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
