use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
};

use axum::{
    Json, Router,
    body::Body,
    extract::Query,
    http::{HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::post,
};
use reqwest::Method;
use serde_json::{Map, Value, json};
use tokio::io::AsyncWriteExt;

use crate::{
    App, AppState, accounts::Profile, catalog, model_compat::status, model_http::FetchError,
    storage,
};

const CATEGORIES: &[&str] = &[
    "bgm",
    "ambient",
    "blip",
    "live2d",
    "vrm",
    "character",
    "temp",
];

const UNSAFE_EXTENSIONS: &[&str] = &[
    ".php",
    ".exe",
    ".com",
    ".dll",
    ".pif",
    ".application",
    ".gadget",
    ".msi",
    ".jar",
    ".cmd",
    ".bat",
    ".reg",
    ".sh",
    ".py",
    ".js",
    ".jse",
    ".jsp",
    ".pdf",
    ".html",
    ".htm",
    ".hta",
    ".vb",
    ".vbs",
    ".vbe",
    ".cpl",
    ".msc",
    ".scr",
    ".sql",
    ".iso",
    ".img",
    ".dmg",
    ".ps1",
    ".ps1xml",
    ".ps2",
    ".ps2xml",
    ".psc1",
    ".psc2",
    ".msh",
    ".msh1",
    ".msh2",
    ".mshxml",
    ".msh1xml",
    ".msh2xml",
    ".scf",
    ".lnk",
    ".inf",
    ".doc",
    ".docm",
    ".docx",
    ".dot",
    ".dotm",
    ".dotx",
    ".xls",
    ".xlsm",
    ".xlsx",
    ".xlt",
    ".xltm",
    ".xltx",
    ".xlam",
    ".ppt",
    ".pptm",
    ".pptx",
    ".pot",
    ".potm",
    ".potx",
    ".ppam",
    ".ppsx",
    ".ppsm",
    ".pps",
    ".sldx",
    ".sldm",
    ".ws",
];

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/assets/get", post(get_assets))
        .route("/api/assets/download", post(download))
        .route("/api/assets/delete", post(delete))
        .route("/api/assets/character", post(character_assets))
}

async fn get_assets(Profile(app): Profile) -> Response {
    let app = app.clone();
    match storage::blocking(move || get_assets_blocking(&app)).await {
        Ok(output) => Json(output).into_response(),
        Err(error) => {
            eprintln!("Failed to list assets: {}", error.1);
            Json(json!({})).into_response()
        }
    }
}

fn get_assets_blocking(app: &App) -> crate::ApiResult<Map<String, Value>> {
    let root = storage::path(&app.user_data.profile, &["assets"])?;
    let mut output = Map::new();
    if !root.is_dir() {
        return Ok(output);
    }
    ensure_folders_exist(&root)?;
    let folders = fs::read_dir(&root)?;
    for entry in folders {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let folder = entry.file_name().to_string_lossy().into_owned();
        if folder == "temp" {
            continue;
        }
        match folder.as_str() {
            "live2d" => {
                let mut files = Vec::new();
                let path = root.join(&folder);
                for file in recursive_files(&path)? {
                    let name = file.to_string_lossy();
                    if name.contains("model") && name.ends_with(".json") {
                        files.push(client_relative(&app.user_data.profile, &file)?);
                    }
                }
                output.insert(folder, json!(files));
            }
            "vrm" => {
                let mut models = Vec::new();
                let mut animations = Vec::new();
                for (subfolder, list) in [("model", &mut models), ("animation", &mut animations)] {
                    for file in recursive_files(&root.join("vrm").join(subfolder))? {
                        if !file.to_string_lossy().ends_with(".placeholder") {
                            list.push(client_relative(&app.user_data.profile, &file)?);
                        }
                    }
                }
                output.insert(folder, json!({ "model": models, "animation": animations }));
            }
            _ => {
                let files = fs::read_dir(root.join(&folder))?
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .filter(|name| name != ".placeholder")
                    .map(|name| format!("assets/{folder}/{name}"))
                    .collect::<Vec<_>>();
                output.insert(folder, json!(files));
            }
        }
    }
    Ok(output)
}

fn ensure_folders_exist(root: &Path) -> io::Result<()> {
    for category in CATEGORIES {
        let folder = root.join(category);
        if folder.exists() && !folder.is_dir() {
            fs::remove_file(&folder)?;
        }
        if !folder.exists() {
            fs::create_dir_all(folder)?;
        }
    }
    Ok(())
}

fn recursive_files(directory: &Path) -> io::Result<Vec<PathBuf>> {
    if !directory.exists() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            files.extend(recursive_files(&entry.path())?);
        } else {
            files.push(entry.path());
        }
    }
    Ok(files)
}

fn client_relative(root: &Path, path: &Path) -> crate::ApiResult<String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| crate::ApiError::internal("Asset file is outside the user data directory"))?;
    Ok(relative
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/"))
}

async fn download(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let Some(raw_url) = body.get("url").filter(|value| storage::truthy(value)) else {
        eprintln!("Asset download failed: Must be a valid URL");
        return status(StatusCode::BAD_REQUEST);
    };
    let url = storage::string_coercion(Some(raw_url));
    let Ok(parsed) = url::Url::parse(&url) else {
        eprintln!("Asset download failed: Must be a valid URL");
        return status(StatusCode::BAD_REQUEST);
    };
    let host = parsed.host_str().unwrap_or_default();
    if !allowed_import_domains(&app, host) {
        eprintln!(
            "Received an import for \"{host}\", but site is not whitelisted. This domain must be added to the config key \"whitelistImportDomains\" to allow import from this source."
        );
        return status(StatusCode::NOT_FOUND);
    }
    let Some(category) = body
        .get("category")
        .and_then(Value::as_str)
        .filter(|category| CATEGORIES.contains(category))
    else {
        eprintln!("Bad request: unsupported asset category.");
        return status(StatusCode::BAD_REQUEST);
    };
    let Some(filename) = body.get("filename").and_then(Value::as_str) else {
        return text_error(
            StatusCode::BAD_REQUEST,
            "Illegal character in filename; only alphanumeric, '_', '-' are accepted.",
        );
    };
    if let Err(message) = validate_filename(filename) {
        return text_error(StatusCode::BAD_REQUEST, message);
    }

    let app = app.clone();
    let category = category.to_owned();
    let filename = filename.to_owned();
    let category_for_path = category.clone();
    let app_for_paths = app.clone();
    let destination = match storage::blocking(move || {
        let root = storage::path(&app_for_paths.user_data.profile, &["assets"])?;
        ensure_folders_exist(&root)?;
        Ok((
            root.join("temp").join(&filename),
            root.join(&category_for_path).join(&filename),
        ))
    })
    .await
    {
        Ok(paths) => paths,
        Err(error) => {
            eprintln!("Failed to prepare asset download: {}", error.1);
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let (temp_path, file_path) = destination;

    let mut response = match app
        .model_http
        .fetch(Method::GET, &url, Default::default(), None)
        .await
    {
        Ok(response) if response.status().is_success() => response,
        Ok(response) => {
            let error = FetchError::unknown(format!("Unexpected response {}", response.status()));
            eprintln!("{error}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
        Err(error) => {
            eprintln!("{error}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };

    if tokio::fs::try_exists(&temp_path).await.unwrap_or(false)
        && let Err(error) = tokio::fs::remove_file(&temp_path).await
    {
        eprintln!("{error}");
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let mut file = match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .await
    {
        Ok(file) => file,
        Err(error) => {
            eprintln!("{error}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if let Err(error) = file.write_all(&chunk).await {
                    eprintln!("{error}");
                    return status(StatusCode::INTERNAL_SERVER_ERROR);
                }
            }
            Ok(None) => break,
            Err(error) => {
                eprintln!("{error}");
                return status(StatusCode::INTERNAL_SERVER_ERROR);
            }
        }
    }
    if let Err(error) = file.flush().await {
        eprintln!("{error}");
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    }
    drop(file);

    if category == "character" {
        let bytes = match tokio::fs::read(&temp_path).await {
            Ok(bytes) => bytes,
            Err(error) => {
                eprintln!("{error}");
                return status(StatusCode::INTERNAL_SERVER_ERROR);
            }
        };
        let content_type = mime_guess::from_path(&temp_path)
            .first_raw()
            .unwrap_or("application/octet-stream");
        let mut response = Response::new(Body::from(bytes));
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(content_type)
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
        );
        if let Err(error) = tokio::fs::remove_file(temp_path).await {
            eprintln!("{error}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
        return response;
    }

    if let Err(error) = tokio::fs::copy(&temp_path, &file_path).await {
        eprintln!("{error}");
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    }
    if let Err(error) = tokio::fs::remove_file(temp_path).await {
        eprintln!("{error}");
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    }
    StatusCode::OK.into_response()
}

async fn delete(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let Some(category) = body
        .get("category")
        .and_then(Value::as_str)
        .filter(|category| CATEGORIES.contains(category))
    else {
        eprintln!("Bad request: unsupported asset category.");
        return status(StatusCode::BAD_REQUEST);
    };
    let Some(filename) = body.get("filename").and_then(Value::as_str) else {
        return text_error(
            StatusCode::BAD_REQUEST,
            "Illegal character in filename; only alphanumeric, '_', '-' are accepted.",
        );
    };
    if let Err(message) = validate_filename(filename) {
        return text_error(StatusCode::BAD_REQUEST, message);
    }
    let path = app
        .user_data
        .profile
        .join("assets")
        .join(category)
        .join(filename);
    if !path.exists() {
        eprintln!("Asset not found.");
        return status(StatusCode::BAD_REQUEST);
    }
    match tokio::fs::remove_file(path).await {
        Ok(()) => status(StatusCode::OK),
        Err(error) => {
            eprintln!("{error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn character_assets(
    Profile(app): Profile,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let Some(raw_name) = query.get("name") else {
        return status(StatusCode::BAD_REQUEST);
    };
    let name = storage::sanitize_filename(raw_name);
    let Some(category) = query
        .get("category")
        .filter(|value| CATEGORIES.contains(&value.as_str()))
        .cloned()
    else {
        eprintln!("Bad request: unsupported asset category.");
        return status(StatusCode::BAD_REQUEST);
    };
    let directory = app
        .user_data
        .profile
        .join("characters")
        .join(&name)
        .join(&category);
    match storage::blocking(move || character_assets_blocking(&directory, &name, &category)).await {
        Ok(output) => Json(output).into_response(),
        Err(_) => {
            eprintln!("Failed to read character assets");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

fn character_assets_blocking(
    directory: &Path,
    name: &str,
    category: &str,
) -> crate::ApiResult<Vec<String>> {
    let mut output = Vec::new();
    if !directory.is_dir() {
        return Ok(output);
    }
    if category == "live2d" {
        for folder in fs::read_dir(directory)? {
            let folder = folder?;
            if !folder.file_type()?.is_dir() {
                continue;
            }
            for entry in fs::read_dir(folder.path())? {
                let entry = entry?;
                let file = entry.file_name().to_string_lossy().into_owned();
                if file.contains("model") && file.ends_with(".json") {
                    output.push(
                        Path::new("characters")
                            .join(name)
                            .join(category)
                            .join(folder.file_name())
                            .join(file)
                            .to_string_lossy()
                            .replace(std::path::MAIN_SEPARATOR, "/"),
                    );
                }
            }
        }
        return Ok(output);
    }
    for entry in fs::read_dir(directory)? {
        let name_part = entry?.file_name().to_string_lossy().into_owned();
        if name_part != ".placeholder" {
            output.push(format!("/characters/{name}/{category}/{name_part}"));
        }
    }
    Ok(output)
}

fn allowed_import_domains(app: &App, host: &str) -> bool {
    catalog::config_json(&app.config, "whitelistImportDomains", json!([]))
        .as_array()
        .is_some_and(|domains| domains.iter().any(|domain| domain.as_str() == Some(host)))
}

fn validate_filename(filename: &str) -> Result<(), &'static str> {
    if filename.is_empty()
        || !filename
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err("Illegal character in filename; only alphanumeric, '_', '-' are accepted.");
    }
    let extension = Path::new(filename)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{}", extension.to_ascii_lowercase()))
        .unwrap_or_default();
    if UNSAFE_EXTENSIONS.contains(&extension.as_str()) {
        return Err("Forbidden file extension.");
    }
    if filename.starts_with('.') {
        return Err("Filename cannot start with '.'");
    }
    if storage::sanitize_filename(filename) != filename {
        return Err("Reserved or long filename.");
    }
    Ok(())
}

fn text_error(status: StatusCode, message: &'static str) -> Response {
    (status, Html(message)).into_response()
}
