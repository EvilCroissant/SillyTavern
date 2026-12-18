use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::UNIX_EPOCH,
};

use axum::{
    Json, Router,
    body::Body,
    extract::Query,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD_NO_PAD};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use crate::{App, AppState, accounts::Profile, model_compat::status, storage};

const CATEGORIES: &[&str] = &[
    "images",
    "files",
    "chats",
    "groupChats",
    "avatarThumbnails",
    "backgroundThumbnails",
    "personaThumbnails",
    "chatBackups",
    "settingsBackups",
];

struct TokenEntry {
    handle: String,
    paths: HashMap<String, PathBuf>,
}

static TOKENS: OnceLock<Mutex<HashMap<String, TokenEntry>>> = OnceLock::new();

#[derive(Clone)]
pub(crate) struct BinaryPreview;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/data-maid/report", post(report))
        .route("/api/data-maid/finalize", post(finalize))
        .route("/api/data-maid/view", get(view))
        .route("/api/data-maid/delete", post(delete))
}

fn token_store() -> &'static Mutex<HashMap<String, TokenEntry>> {
    TOKENS.get_or_init(Default::default)
}

async fn report(Profile(app): Profile) -> Response {
    let handle = app.user_data.handle.clone();
    let root = app.user_data.profile.clone();
    let (sanitized, paths) = match tokio::task::spawn_blocking(move || {
        let mut scanned = scan_profile(&root, &handle);
        let mut files = HashMap::new();
        let mut sanitized = Map::new();
        for &category in CATEGORIES {
            let paths = scanned.remove(category).unwrap_or_default();
            let mut records = Vec::with_capacity(paths.len());
            for path in paths {
                let hash = storage::sha256_hex(path.to_string_lossy().as_bytes());
                records.push(sanitize_record(
                    &path,
                    &hash,
                    matches!(category, "images" | "chats"),
                ));
                files.insert(hash, path);
            }
            sanitized.insert(category.to_owned(), Value::Array(records));
        }
        (sanitized, files)
    })
    .await
    {
        Ok(report) => report,
        Err(error) => {
            eprintln!("Data Maid scan failed: {error}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let handle = app.user_data.handle.clone();
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let Ok(mut tokens) = token_store().lock() else {
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    };
    tokens.retain(|_, entry| entry.handle != handle);
    tokens.insert(token.clone(), TokenEntry { handle, paths });
    Json(json!({ "report": sanitized, "token": token })).into_response()
}

fn sanitize_record(path: &Path, hash: &str, with_parent: bool) -> Value {
    let metadata = fs::metadata(path).ok();
    let mut record = Map::new();
    record.insert(
        "name".into(),
        json!(path.file_name().unwrap_or_default().to_string_lossy()),
    );
    record.insert("hash".into(), json!(hash));
    if with_parent {
        record.insert(
            "parent".into(),
            json!(
                path.parent()
                    .and_then(Path::file_name)
                    .unwrap_or_default()
                    .to_string_lossy()
            ),
        );
    }
    if let Some(metadata) = metadata {
        record.insert("size".into(), json!(metadata.len()));
        if let Ok(modified) = metadata.modified()
            && let Ok(duration) = modified.duration_since(UNIX_EPOCH)
        {
            record.insert("mtime".into(), json!(duration.as_secs_f64() * 1000.0));
        }
    }
    Value::Object(record)
}

fn scan_profile(root: &Path, handle: &str) -> HashMap<&'static str, Vec<PathBuf>> {
    let mut result: HashMap<&'static str, Vec<PathBuf>> = HashMap::new();
    let mut known_images = HashSet::new();
    let mut known_files = HashSet::new();

    let group_chats = regular_files(&root.join("group chats"));
    let character_chats = entries(&root.join("chats"))
        .into_iter()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .flat_map(|entry| regular_files(&entry.path()));
    for path in group_chats.into_iter().chain(character_chats) {
        if path.extension().is_none_or(|ext| ext != "jsonl") {
            continue;
        }
        let Ok(file) = fs::File::open(path) else {
            continue;
        };
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        let mut first = true;
        while let Ok(1..) = reader.read_until(b'\n', &mut line) {
            let message = serde_json::from_str(&String::from_utf8_lossy(&line));
            line.clear();
            let Ok(message): Result<Value, _> = message else {
                continue;
            };
            if !storage::truthy(&message) {
                continue;
            }
            if first {
                collect_metadata(
                    &message["chat_metadata"],
                    root,
                    &mut known_images,
                    &mut known_files,
                );
                first = false;
            }
            collect_message(&message, root, &mut known_images, &mut known_files);
        }
    }
    let known_group_chats = collect_groups(root, &mut known_images, &mut known_files);
    collect_settings_files(root, &mut known_files);
    collect_images(root, &known_images, result.entry("images").or_default());
    collect_files(root, &known_files, result.entry("files").or_default());
    collect_loose_chats(root, result.entry("chats").or_default());
    collect_group_chats(
        root,
        &known_group_chats,
        result.entry("groupChats").or_default(),
    );
    collect_thumbnails(
        root,
        "thumbnails/avatar",
        "characters",
        result.entry("avatarThumbnails").or_default(),
    );
    collect_thumbnails(
        root,
        "thumbnails/bg",
        "backgrounds",
        result.entry("backgroundThumbnails").or_default(),
    );
    collect_thumbnails(
        root,
        "thumbnails/persona",
        "User Avatars",
        result.entry("personaThumbnails").or_default(),
    );
    collect_prefix(
        root,
        "backups",
        "chat_",
        result.entry("chatBackups").or_default(),
    );
    collect_prefix(
        root,
        "backups",
        &format!("settings_{handle}_"),
        result.entry("settingsBackups").or_default(),
    );
    result
}

fn collect_message(
    message: &Value,
    root: &Path,
    known_images: &mut HashSet<PathBuf>,
    known_files: &mut HashSet<PathBuf>,
) {
    let extra = &message["extra"];
    for value in [extra.get("image"), extra.get("video")]
        .into_iter()
        .flatten()
    {
        add_known_path(known_images, value, root, true);
    }
    if let Some(swipes) = extra["image_swipes"].as_array() {
        for value in swipes {
            add_known_path(known_images, value, root, true);
        }
    }
    if let Some(media) = extra["media"].as_array() {
        for item in media {
            add_known_path(known_images, &item["url"], root, true);
        }
    }
    add_known_path(known_files, &extra["file"]["url"], root, false);
    if let Some(files) = extra["files"].as_array() {
        for item in files {
            add_known_path(known_files, &item["url"], root, false);
        }
    }
}

fn collect_metadata(
    item: &Value,
    root: &Path,
    known_images: &mut HashSet<PathBuf>,
    known_files: &mut HashSet<PathBuf>,
) {
    if let Some(backgrounds) = item["chat_backgrounds"].as_array() {
        for background in backgrounds {
            add_known_path(known_images, background, root, true);
        }
    }
    if let Some(attachments) = item["attachments"].as_array() {
        for attachment in attachments {
            add_known_path(known_files, &attachment["url"], root, false);
        }
    }
}

fn entries(directory: &Path) -> Vec<fs::DirEntry> {
    let mut entries: Vec<_> = fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    entries
}

fn regular_files(directory: &Path) -> Vec<PathBuf> {
    entries(directory)
        .into_iter()
        .filter_map(|entry| {
            entry
                .file_type()
                .ok()
                .filter(fs::FileType::is_file)
                .map(|_| entry.path())
        })
        .collect()
}

fn collect_images(root: &Path, known: &HashSet<PathBuf>, output: &mut Vec<PathBuf>) {
    let directory = root.join("user/images");
    for entry in entries(&directory) {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_file() && !known.contains(&entry.path()) {
            output.push(entry.path());
        } else if kind.is_dir() {
            for path in regular_files(&entry.path()) {
                if !known.contains(&path) {
                    output.push(path);
                }
            }
        }
    }
}

fn collect_files(root: &Path, known: &HashSet<PathBuf>, output: &mut Vec<PathBuf>) {
    for path in regular_files(&root.join("user/files")) {
        if !known.contains(&path) {
            output.push(path);
        }
    }
}

fn collect_loose_chats(root: &Path, output: &mut Vec<PathBuf>) {
    let known: HashSet<String> = regular_files(&root.join("characters"))
        .into_iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "png"))
        .filter_map(|path| {
            path.file_stem()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .collect();
    for directory in entries(&root.join("chats")) {
        if !directory.file_type().is_ok_and(|kind| kind.is_dir())
            || directory.file_name().to_string_lossy().as_ref() == ""
            || known.contains(&directory.file_name().to_string_lossy().into_owned())
        {
            continue;
        }
        output.extend(
            regular_files(&directory.path())
                .into_iter()
                .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl")),
        );
    }
}

fn collect_group_chats(root: &Path, known: &HashSet<String>, output: &mut Vec<PathBuf>) {
    output.extend(
        regular_files(&root.join("group chats"))
            .into_iter()
            .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
            .filter(|path| {
                path.file_stem()
                    .is_none_or(|name| !known.contains(&name.to_string_lossy().into_owned()))
            }),
    );
}

fn collect_thumbnails(root: &Path, thumbnails: &str, source: &str, output: &mut Vec<PathBuf>) {
    let known: HashSet<String> = regular_files(&root.join(source))
        .into_iter()
        .filter_map(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .collect();
    output.extend(
        regular_files(&root.join(thumbnails))
            .into_iter()
            .filter(|path| {
                path.file_name()
                    .is_none_or(|name| !known.contains(&name.to_string_lossy().into_owned()))
            }),
    );
}

fn collect_prefix(root: &Path, directory: &str, prefix: &str, output: &mut Vec<PathBuf>) {
    output.extend(
        regular_files(&root.join(directory))
            .into_iter()
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(prefix))
            }),
    );
}

fn collect_groups(
    root: &Path,
    known_images: &mut HashSet<PathBuf>,
    known_files: &mut HashSet<PathBuf>,
) -> HashSet<String> {
    let mut known_chats = HashSet::new();
    for path in regular_files(&root.join("groups"))
        .into_iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
    {
        let Ok(group) = storage::read_json::<Value>(&path) else {
            continue;
        };
        if let Some(id) = group["chat_id"].as_str() {
            known_chats.insert(id.to_owned());
        }
        if let Some(chats) = group["chats"].as_array() {
            known_chats.extend(chats.iter().filter_map(Value::as_str).map(str::to_owned));
        }
        collect_metadata(&group["chat_metadata"], root, known_images, known_files);
        if let Some(past) = group["past_metadata"].as_object() {
            for metadata in past.values() {
                collect_metadata(metadata, root, known_images, known_files);
            }
        } else if let Some(past) = group["past_metadata"].as_array() {
            for metadata in past {
                collect_metadata(metadata, root, known_images, known_files);
            }
        }
    }
    known_chats
}

fn collect_settings_files(root: &Path, known: &mut HashSet<PathBuf>) {
    let path = root.join("settings.json");
    let Ok(text) = fs::read_to_string(path) else {
        return;
    };
    let Ok(settings) = serde_json::from_str::<Value>(&text) else {
        return;
    };
    if let Some(files) = settings["extension_settings"]["attachments"].as_array() {
        for file in files {
            add_known_path(known, &file["url"], root, false);
        }
    }
    if let Some(characters) = settings["extension_settings"]["character_attachments"].as_object() {
        for files in characters.values().filter_map(Value::as_array) {
            for file in files {
                add_known_path(known, &file["url"], root, false);
            }
        }
    }
}

fn add_known_path(known: &mut HashSet<PathBuf>, value: &Value, root: &Path, is_media: bool) {
    let Some(value) = value.as_str().filter(|value| !value.is_empty()) else {
        return;
    };
    if is_media && (value.starts_with("http") || value.starts_with("data:")) {
        return;
    }
    known.insert(crate::images::joined_path(root, value));
    if is_media
        && value.contains('%')
        && let Ok(decoded) = crate::images::decode_uri_path(value)
    {
        known.insert(crate::images::joined_path(root, &decoded));
    }
}

async fn finalize(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body.filter(|Json(body)| storage::truthy(&body["token"])) else {
        return status(StatusCode::BAD_REQUEST);
    };
    let token = storage::string_coercion(body.get("token"));
    let Ok(mut tokens) = token_store().lock() else {
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    };
    if tokens
        .get(&token)
        .is_none_or(|entry| entry.handle != app.user_data.handle)
    {
        return status(StatusCode::FORBIDDEN);
    }
    tokens.remove(&token);
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Deserialize)]
struct ViewQuery {
    token: Option<String>,
    hash: Option<String>,
}

async fn view(
    Profile(app): Profile,
    Query(query): Query<ViewQuery>,
    headers: HeaderMap,
) -> Response {
    let (Some(token), Some(hash)) = (
        query.token.filter(|value| !value.is_empty()),
        query.hash.filter(|value| !value.is_empty()),
    ) else {
        return status(StatusCode::BAD_REQUEST);
    };
    let path = match token_path(&app, &token, &hash) {
        Ok(path) => path,
        Err(code) => return status(code),
    };
    if let Err(code) = check_profile_path(&app.user_data.profile, &path).await {
        return status(code);
    }
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return status(StatusCode::NOT_FOUND);
        }
        Err(_) => return status(StatusCode::INTERNAL_SERVER_ERROR),
    };
    let mime = mime_guess::from_path(&path)
        .first_raw()
        .unwrap_or("text/plain");
    let (tag, length) = match preview_etag(&mut file).await {
        Ok(result) => result,
        Err(_) => return status(StatusCode::INTERNAL_SERVER_ERROR),
    };
    let mut response = if preview_fresh(&headers, &tag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        let stream = ReaderStream::new(file.take(length));
        let mut response = Response::new(Body::from_stream(stream));
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(mime).unwrap_or_else(|_| HeaderValue::from_static("text/plain")),
        );
        response
            .headers_mut()
            .insert(header::CONTENT_LENGTH, length.into());
        response.extensions_mut().insert(BinaryPreview);
        response
    };
    response
        .headers_mut()
        .insert(header::ETAG, tag.parse().expect("valid weak ETag"));
    response
}

async fn preview_etag(file: &mut tokio::fs::File) -> std::io::Result<(String, u64)> {
    let mut hash = ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY);
    let mut buffer = [0; 16 * 1024];
    let mut length = 0;
    loop {
        let count = file.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
        length += count as u64;
    }
    file.rewind().await?;
    let digest = STANDARD_NO_PAD.encode(hash.finish());
    Ok((format!("W/\"{length:x}-{digest}\""), length))
}

fn preview_fresh(headers: &HeaderMap, etag: &str) -> bool {
    if headers.contains_key(header::IF_MODIFIED_SINCE)
        || headers.get_all(header::CACHE_CONTROL).iter().any(|value| {
            value
                .to_str()
                .is_ok_and(|value| value.split(',').any(|part| part.trim() == "no-cache"))
        })
    {
        return false;
    }
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',').map(str::trim))
        .any(|value| value == "*" || value == etag || value == etag.trim_start_matches("W/"))
}

async fn delete(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    if !storage::truthy(&body["token"]) {
        return status(StatusCode::BAD_REQUEST);
    }
    let Some(hashes) = body["hashes"]
        .as_array()
        .filter(|hashes| !hashes.is_empty())
    else {
        return status(StatusCode::BAD_REQUEST);
    };
    let Some(token) = body["token"].as_str() else {
        return status(StatusCode::FORBIDDEN);
    };
    let paths = {
        let Ok(tokens) = token_store().lock() else {
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        };
        let Some(entry) = tokens
            .get(token)
            .filter(|entry| entry.handle == app.user_data.handle)
        else {
            return status(StatusCode::FORBIDDEN);
        };
        hashes
            .iter()
            .filter_map(Value::as_str)
            .filter_map(|hash| entry.paths.get(hash).cloned())
            .collect::<Vec<_>>()
    };
    for path in paths {
        match check_profile_path(&app.user_data.profile, &path).await {
            Ok(()) => {}
            Err(StatusCode::FORBIDDEN | StatusCode::NOT_FOUND) => continue,
            Err(code) => return status(code),
        }
        match tokio::fs::remove_file(path).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return status(StatusCode::INTERNAL_SERVER_ERROR),
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

fn token_path(app: &App, token: &str, hash: &str) -> Result<PathBuf, StatusCode> {
    let tokens = token_store()
        .lock()
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let entry = tokens
        .get(token)
        .filter(|entry| entry.handle == app.user_data.handle)
        .ok_or(StatusCode::FORBIDDEN)?;
    entry.paths.get(hash).cloned().ok_or(StatusCode::NOT_FOUND)
}

async fn check_profile_path(root: &Path, path: &Path) -> Result<(), StatusCode> {
    let relative = path.strip_prefix(root).map_err(|_| StatusCode::FORBIDDEN)?;
    let mut checked = root.to_owned();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(StatusCode::FORBIDDEN);
        };
        checked.push(name);
        let metadata = tokio::fs::symlink_metadata(&checked)
            .await
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            })?;
        if metadata.is_symlink() {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    Ok(())
}
