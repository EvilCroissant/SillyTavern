use crate::accounts::Profile;

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};

use axum::{
    Json, Router,
    body::Body,
    extract::OriginalUri,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json, value::RawValue};

use crate::{ApiError, ApiResult, App, AppState, catalog, chat_backups, storage};

#[derive(Default)]
pub struct PreviewCache(HashMap<PathBuf, (ChatRevision, Value)>);

impl PreviewCache {
    pub fn invalidate(&mut self, path: &Path) {
        self.0.remove(path);
    }
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/chats/get", post(get_chat))
        .route("/api/chats/group/get", post(get_chat))
        .route("/api/chats/save", post(save_chat))
        .route("/api/chats/group/save", post(save_chat))
        .route("/api/chats/delete", post(delete_chat))
        .route("/api/chats/group/delete", post(delete_chat))
        .route("/api/chats/rename", post(rename_chat))
        .route("/api/chats/export", post(export_chat))
        .route("/api/chats/group/info", post(group_info))
        .route("/api/characters/chats", post(list_chats))
        .route("/api/chats/search", post(search_chats))
        .route("/api/chats/recent", post(recent))
}

fn basename(name: &str) -> &str {
    name.strip_suffix(".jsonl").unwrap_or(name)
}

fn chat_filename(name: &str) -> String {
    if name.to_ascii_lowercase().ends_with(".jsonl") {
        name.to_owned()
    } else {
        format!("{name}.jsonl")
    }
}

fn character_dir(app: &App, body: &Value) -> ApiResult<PathBuf> {
    let avatar = storage::string_coercion(body.get("avatar_url"));
    let character = avatar.replacen(".png", "", 1);
    storage::path(&app.user_data.profile, &["chats", &character])
}

fn group_dir(app: &App) -> ApiResult<PathBuf> {
    storage::path(&app.user_data.profile, &["group chats"])
}

fn chat_path(app: &App, body: &Value, group: bool, key: &str) -> ApiResult<PathBuf> {
    let dir = if group {
        group_dir(app)?
    } else {
        character_dir(app, body)?
    };
    if group {
        return storage::path(&dir, &[&group_filename(&body["id"])]);
    }
    let name = storage::string_coercion(body.get(key));
    let filename = if key == "chatfile" && Path::new(&name).extension().is_some() {
        name
    } else {
        chat_filename(&name)
    };
    storage::path(&dir, &[&storage::sanitize_filename(&filename)])
}

fn read_chat(path: &Path) -> ApiResult<(bool, Vec<u8>)> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((false, b"[]".to_vec()));
        }
        Err(error) => return Err(error.into()),
    };
    let mut output = vec![b'['];
    for_each_record(file, |index, line| {
        if index > 0 {
            output.push(b',');
        }
        output.extend_from_slice(line.as_bytes());
        Ok(())
    })?;
    output.push(b']');
    Ok((true, output))
}

pub fn for_each_record(
    file: File,
    mut visit: impl FnMut(usize, &str) -> ApiResult<()>,
) -> ApiResult<usize> {
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let mut count = 0;
    while reader.read_line(&mut line)? > 0 {
        let line_text = if count == 0 {
            line.trim_start_matches('\u{feff}')
        } else {
            &line
        }
        .trim();
        if !line_text.is_empty() {
            if !line_text.starts_with('{') {
                return Err(ApiError::internal("Chat contains a non-object record"));
            }
            serde_json::from_str::<&RawValue>(line_text).map_err(ApiError::internal)?;
            visit(count, line_text)?;
            count += 1;
        }
        line.clear();
    }
    Ok(count)
}

async fn get_chat(
    Profile(app): Profile,
    OriginalUri(uri): OriginalUri,
    Json(body): Json<Value>,
) -> ApiResult<Response> {
    let group = uri.path() == "/api/chats/group/get";
    if group && !storage::truthy(&body["id"]) {
        return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
    }
    let result = storage::blocking(move || {
        if !group {
            let directory = character_dir(&app, &body)?;
            if !directory.exists() {
                fs::create_dir_all(&directory)?;
                return Ok((false, b"[]".to_vec()));
            }
            if !storage::truthy(&body["file_name"]) {
                return Ok((false, b"[]".to_vec()));
            }
        }
        read_chat(&chat_path(&app, &body, group, "file_name")?)
    })
    .await;
    let (exists, output) = match result {
        Ok(result) => result,
        Err(ApiError(StatusCode::INTERNAL_SERVER_ERROR, _)) => {
            return Ok((
                StatusCode::INTERNAL_SERVER_ERROR,
                [("x-chat-file-exists", "true")],
                "Internal Server Error",
            )
                .into_response());
        }
        Err(error) => return Err(error),
    };
    Ok((
        [
            (header::CONTENT_TYPE, "application/json"),
            (
                header::HeaderName::from_static("x-chat-file-exists"),
                if exists { "true" } else { "false" },
            ),
        ],
        Body::from(output),
    )
        .into_response())
}

async fn export_chat(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Response> {
    let avatar = storage::string_coercion(body.get("avatar_url"));
    if !storage::truthy(&body["file"])
        || (!storage::truthy(&body["avatar_url"]) && body["is_group"] == false)
        || avatar.contains(['/', '\0'])
        || (cfg!(windows) && avatar.contains('\\'))
    {
        return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
    }
    storage::blocking(move || {
        let directory = if storage::truthy(&body["is_group"]) {
            group_dir(&app)?
        } else {
            character_dir(&app, &body)?
        };
        let name = storage::sanitize_filename(&storage::string_coercion(body.get("file")));
        let path = storage::path(&directory, &[&name])?;
        let error = |status, action| {
            let message = format!(
                "Could not {action} JSONL file to export. Source chat file: {}.",
                path.display()
            );
            (status, Json(json!({ "message": message }))).into_response()
        };
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(error(StatusCode::NOT_FOUND, "find"));
            }
            Err(_) if body["format"] == "jsonl" => {
                return Ok(error(StatusCode::INTERNAL_SERVER_ERROR, "read"));
            }
            Err(_) => return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response()),
        };
        let result = if body["format"] == "jsonl" {
            let mut bytes = Vec::new();
            if file.read_to_end(&mut bytes).is_err() {
                return Ok(error(StatusCode::INTERNAL_SERVER_ERROR, "read"));
            }
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            let Ok(text) = text_export(BufReader::new(file)) else {
                return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
            };
            text
        };
        let name = storage::string_coercion(body.get("exportfilename"));
        Ok(
            Json(json!({ "message": format!("Chat saved to {name}"), "result": result }))
                .into_response(),
        )
    })
    .await
}

fn text_export(mut input: impl BufRead) -> io::Result<String> {
    let mut line = Vec::new();
    let mut output = String::new();
    while input.read_until(b'\n', &mut line)? != 0 {
        let record = serde_json::from_str::<Value>(&String::from_utf8_lossy(&line));
        line.clear();
        let Ok(record) = record else { continue };
        if storage::truthy(&record["is_system"]) || !storage::truthy(&record["mes"]) {
            continue;
        }
        let name = storage::string_coercion(record.get("name"));
        let message = record["extra"]
            .get("display_text")
            .filter(|value| storage::truthy(value))
            .unwrap_or(&record["mes"])
            .as_str()
            .ok_or_else(|| io::Error::other("Chat message is not text"))?;
        output.push_str(&name);
        output.push_str(": ");
        output.push_str(&message.replace("\r\n", "\n"));
        output.push_str("\n\n");
    }
    Ok(output)
}

// A path may refer to a different file after a concurrent replacement even
// when the old open file still has a valid header and the same byte count.
#[derive(PartialEq, Eq)]
struct ChatRevision {
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(windows)]
    created: SystemTime,
}

impl ChatRevision {
    fn from_metadata(metadata: &fs::Metadata) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            size: metadata.len(),
            modified: metadata.modified()?,
            #[cfg(unix)]
            inode: metadata.ino(),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            #[cfg(windows)]
            created: metadata.created()?,
        })
    }

    fn read(path: &Path) -> io::Result<Option<Self>> {
        match fs::metadata(path) {
            Ok(metadata) => Self::from_metadata(&metadata).map(Some),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

fn check_integrity(path: &Path, incoming: &Value, new_chat: bool) -> io::Result<bool> {
    let before = ChatRevision::read(path)?;
    if before.as_ref().is_some_and(|revision| revision.size > 0) {
        let mut reader = match File::open(path) {
            Ok(file) => BufReader::new(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        let mut line = Vec::new();
        reader.read_until(b'\n', &mut line)?;
        let text = String::from_utf8_lossy(&line);
        let Ok(Value::Object(header)) =
            serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
        else {
            return Ok(false);
        };
        if let Some(slug) = header
            .get("chat_metadata")
            .and_then(|meta| meta.get("integrity"))
            && storage::truthy(slug)
            && slug != &incoming["chat_metadata"]["integrity"]
        {
            return Ok(false);
        }
        if new_chat {
            // Only a non-blank second record matters, even in a very large chat.
            line.clear();
            while reader.read_until(b'\n', &mut line)? != 0 {
                if !String::from_utf8_lossy(&line).trim().is_empty() {
                    return Ok(false);
                }
                line.clear();
            }
        }
    }
    Ok(before == ChatRevision::read(path)?)
}

async fn save_chat(
    Profile(app): Profile,
    OriginalUri(uri): OriginalUri,
    Json(body): Json<Value>,
) -> ApiResult<Response> {
    let group = uri.path() == "/api/chats/group/save";
    if group && !storage::truthy(&body["id"]) {
        return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
    }
    let runtime = tokio::runtime::Handle::current();
    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let file = chat_path(&app, &body, group, "file_name")?;
        let records = body["chat"]
            .as_array()
            .ok_or_else(|| ApiError::bad("The request's body.chat is not an array."))?;
        let backup_key = if group {
            storage::string_coercion(body.get("id"))
        } else {
            storage::string_coercion(body.get("avatar_url")).replacen(".png", "", 1)
        };
        let force = storage::truthy(&body["force"]);
        let backups = catalog::config_bool(&app.config, "backups.chat.enabled", true);
        if force && backups {
            chat_backups::preserve_before_overwrite(&app, &backup_key, &file).map_err(|_| {
                ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "An error has occurred, see the console logs for more information.",
                )
            })?;
        } else if !force
            && catalog::config_bool(&app.config, "backups.chat.checkIntegrity", true)
            && !check_integrity(
                &file,
                records.first().unwrap_or(&Value::Null),
                storage::truthy(&body["new_chat"]),
            )?
        {
            return Err(ApiError::bad("integrity"));
        }
        storage::atomic_write(&file, |writer| {
            for (index, record) in records.iter().enumerate() {
                if index > 0 {
                    writer.write_all(b"\n")?;
                }
                serde_json::to_writer(&mut *writer, record).map_err(io::Error::other)?;
            }
            Ok(())
        })?;
        app.user_data.previews.blocking_lock().0.remove(&file);
        if backups {
            chat_backups::schedule(&app, &backup_key, &file, &runtime);
        }
        Ok(Json(json!({ "ok": true })).into_response())
    })
    .await
}

async fn delete_chat(
    Profile(app): Profile,
    OriginalUri(uri): OriginalUri,
    Json(body): Json<Value>,
) -> ApiResult<Response> {
    let group = uri.path() == "/api/chats/group/delete";
    if group && !storage::truthy(&body["id"]) {
        return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
    }
    if !group && !body["chatfile"].is_string() {
        return Ok((StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response());
    }
    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let file = chat_path(&app, &body, group, "chatfile")?;
        match fs::remove_file(&file) {
            Ok(()) => {
                app.user_data.previews.blocking_lock().invalidate(&file);
                Ok(Json(json!({ "ok": true })).into_response())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response())
            }
            Err(error) => Err(error.into()),
        }
    })
    .await
}

async fn rename_chat(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Response> {
    if !storage::truthy(&body["original_file"]) || !storage::truthy(&body["renamed_file"]) {
        return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
    }
    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let dir = if storage::truthy(&body["is_group"]) {
            group_dir(&app)?
        } else {
            character_dir(&app, &body)?
        };
        let old = storage::sanitize_filename(storage::string(&body, "original_file")?);
        let new = storage::sanitize_filename(storage::string(&body, "renamed_file")?);
        let from = storage::path(&dir, &[&old])?;
        let to = storage::path(&dir, &[&new])?;
        if !from.is_file() || to.exists() {
            return Ok((StatusCode::BAD_REQUEST, Json(json!({ "error": true }))).into_response());
        }
        fs::rename(&from, &to)?;
        let mut cache = app.user_data.previews.blocking_lock();
        cache.invalidate(&from);
        cache.invalidate(&to);
        Ok(Json(
            json!({ "ok": true, "sanitizedFileName": to.file_stem().and_then(|s| s.to_str()) }),
        )
        .into_response())
    })
    .await
}

fn size_label(bytes: u64) -> String {
    if bytes == 0 {
        return "0B".into();
    }
    let mut amount = bytes as f64;
    let mut unit = 0;
    let units = ["B", "KB", "MB", "GB", "TB", "PB", "EB"];
    while amount >= 1024.0 && unit < units.len() - 1 {
        amount /= 1024.0;
        unit += 1;
    }
    let amount = format!("{amount:.2}");
    format!(
        "{}{}",
        amount.trim_end_matches('0').trim_end_matches('.'),
        units[unit]
    )
}

pub(crate) fn preview(
    app: &App,
    file: &Path,
    name: &str,
    with_metadata: bool,
    query: &[&str],
) -> ApiResult<Value> {
    let file_handle = File::open(file)?;
    let stat = file_handle.metadata()?;
    let revision = ChatRevision::from_metadata(&stat)?;
    let modified = revision.modified;
    let cacheable = query.is_empty() && !with_metadata;
    if cacheable
        && let Some((cached, data)) = app.user_data.previews.blocking_lock().0.get(file)
        && *cached == revision
    {
        return Ok(data.clone());
    }

    let mut reader = BufReader::new(file_handle);
    let mut line = Vec::new();
    let mut last = Vec::new();
    let mut header = None;
    let mut count = 0usize;
    let mut unmatched: Vec<_> = query.to_vec();
    while reader.read_until(b'\n', &mut line)? > 0 {
        if count == 0 && with_metadata {
            let text = String::from_utf8_lossy(&line);
            header = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok();
        } else if count > 0
            && !unmatched.is_empty()
            && let Ok(message) = serde_json::from_str::<Value>(&String::from_utf8_lossy(&line))
            && let Some(text) = message["mes"].as_str()
        {
            let text = text.to_lowercase();
            unmatched.retain(|term| !text.contains(term));
        }
        std::mem::swap(&mut last, &mut line);
        line.clear();
        count += 1;
    }

    let has_tail = !matches!(last.as_slice(), b"" | b"\n" | b"\r\n" | b"\r");
    let mut info = json!({
        "match": has_tail && unmatched.is_empty(),
        "file_id": basename(name),
        "file_name": name,
        "file_size": size_label(stat.len()),
        "chat_items": 0,
        "mes": "[The chat is empty]",
        "last_mes": storage::millis(modified)
    });
    if let Some(header) = header
        && (header["chat_metadata"].is_object() || header["chat_metadata"].is_array())
    {
        info["chat_metadata"] = header["chat_metadata"].clone();
    }
    if has_tail {
        let last = String::from_utf8_lossy(&last);
        let last = serde_json::from_str::<Value>(last.trim_start_matches('\u{feff}'))
            .unwrap_or(Value::Null);
        let valid = storage::truthy(&last["name"])
            || storage::truthy(&last["character_name"])
            || storage::truthy(&last["chat_metadata"]);
        info["chat_items"] = json!(count.saturating_sub(if valid { 1 } else { 2 }));
        info["mes"] = if valid && storage::truthy(&last["mes"]) {
            last["mes"].clone()
        } else {
            json!("[The message is empty]")
        };
        if valid {
            info["last_mes"] = if storage::truthy(&last["send_date"]) {
                last["send_date"].clone()
            } else {
                json!(storage::iso_date(
                    modified + std::time::Duration::from_micros(500)
                ))
            };
        }
    }

    if cacheable && info["mes"].as_str().is_some_and(|text| text.len() <= 4096) {
        let mut cache = app.user_data.previews.blocking_lock();
        if cache.0.len() >= 256 {
            cache.0.clear();
        }
        cache.0.insert(file.to_owned(), (revision, info.clone()));
    }
    Ok(info)
}

async fn list_chats(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    storage::blocking(move || {
        let avatar = body["avatar_url"].as_str().unwrap_or_default();
        let Some(character) = crate::characters::chats_folder(avatar) else {
            return Ok(Json(json!({ "error": true })));
        };
        let dir = storage::path(&app.user_data.profile, &["chats", &character])?;
        if !dir.is_dir() {
            return Ok(Json(json!({ "error": true })));
        }
        let mut output = Vec::new();
        for name in storage::list(&dir, "jsonl")? {
            if storage::truthy(&body["simple"]) {
                output.push(json!({ "file_name": name, "file_id": basename(&name) }));
            } else if let Ok(value) = preview(
                &app,
                &dir.join(&name),
                &name,
                storage::truthy(&body["metadata"]),
                &[],
            ) {
                output.push(value);
            }
        }
        Ok(Json(json!(output)))
    })
    .await
}

async fn group_info(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Response> {
    if !storage::truthy(&body["id"]) {
        return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
    }
    storage::blocking(move || {
        let file = chat_path(&app, &body, true, "id")?;
        let name = file
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        match preview(&app, &file, name, false, &[]) {
            Ok(value) => Ok(Json(value).into_response()),
            Err(ApiError(StatusCode::NOT_FOUND, _)) => {
                Ok(Json(json!({ "match": false })).into_response())
            }
            Err(error) => Err(error),
        }
    })
    .await
}

fn group_filename(id: &Value) -> String {
    storage::sanitize_filename(&format!("{}.jsonl", storage::string_coercion(Some(id))))
}

async fn search_chats(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    storage::blocking(move || {
        let query = body["query"].as_str().unwrap_or_default().to_lowercase();
        let terms: Vec<_> = query.split_whitespace().collect();
        let (dir, files) = if storage::truthy(&body["group_id"]) {
            let groups = storage::path(&app.user_data.profile, &["groups"])?;
            let group = storage::list(&groups, "json")?
                .into_iter()
                .find_map(|name| {
                    let group = storage::read_json::<Value>(&groups.join(name)).ok()?;
                    (group["id"] == body["group_id"]).then_some(group)
                });
            let Some(group) = group else {
                return Ok(Json(json!([])));
            };
            let files = group["chats"]
                .as_array()
                .into_iter()
                .flatten()
                .map(group_filename)
                .collect();
            (group_dir(&app)?, files)
        } else {
            let avatar = body["avatar_url"].as_str().unwrap_or_default();
            let character = storage::sanitize_filename(&avatar.replacen(".png", "", 1));
            if character.is_empty() {
                return Ok(Json(json!([])));
            }
            let dir = storage::path(&app.user_data.profile, &["chats", &character])?;
            let files = storage::list(&dir, "jsonl")?;
            (dir, files)
        };
        let mut output = Vec::new();
        for name in files {
            let file = storage::path(&dir, &[&name])?;
            let Ok(info) = preview(&app, &file, &name, false, &terms) else {
                continue;
            };
            let id = basename(&name);
            if info["match"] == true || terms.iter().all(|term| id.to_lowercase().contains(term)) {
                let text = info["mes"].as_str().unwrap_or_default();
                let tail = match text.char_indices().rev().nth(400) {
                    Some((offset, ch)) => format!("...{}", &text[offset + ch.len_utf8()..]),
                    None => text.to_owned(),
                };
                output.push(json!({
                    "file_name": id,
                    "file_size": info["file_size"],
                    "message_count": info["chat_items"],
                    "last_mes": info["last_mes"],
                    "preview_message": tail,
                }));
            }
        }
        Ok(Json(json!(output)))
    })
    .await
}

struct RecentChat {
    file: PathBuf,
    name: String,
    avatar: Option<String>,
    group: Option<Value>,
    modified: SystemTime,
}

fn collect_recent(
    chats: &mut Vec<RecentChat>,
    dir: &Path,
    name: String,
    avatar: Option<String>,
    group: Option<Value>,
) -> ApiResult<()> {
    let file = storage::path(dir, &[&name])?;
    if let Ok(stat) = fs::metadata(&file)
        && stat.is_file()
    {
        chats.push(RecentChat {
            file,
            name,
            avatar,
            group,
            modified: stat.modified()?,
        });
    }
    Ok(())
}

async fn recent(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    storage::blocking(move || {
        let dir = storage::path(&app.user_data.profile, &["chats"])?;
        let characters = storage::path(&app.user_data.profile, &["characters"])?;
        let groups = storage::path(&app.user_data.profile, &["groups"])?;
        let group_chats = group_dir(&app)?;

        let mut chats = Vec::new();
        for name in storage::list(&dir, "jsonl")? {
            collect_recent(&mut chats, &dir, name, None, None)?;
        }
        for avatar in storage::list(&characters, "png")? {
            let Some(folder) = crate::characters::chats_folder(&avatar) else {
                continue;
            };
            let path = storage::path(&dir, &[&folder])?;
            for name in storage::list(&path, "jsonl")? {
                collect_recent(&mut chats, &path, name, Some(avatar.clone()), None)?;
            }
        }
        for group in storage::list(&groups, "json")? {
            let Ok(group) = storage::read_json::<Value>(&storage::path(&groups, &[&group])?) else {
                continue;
            };
            let Some(id) = group
                .get("id")
                .filter(|id| id.is_string() || id.is_number())
            else {
                continue;
            };
            for chat in group["chats"].as_array().into_iter().flatten() {
                if let Err(error) = collect_recent(
                    &mut chats,
                    &group_chats,
                    group_filename(chat),
                    None,
                    Some(id.clone()),
                ) {
                    eprintln!("Skipping a group chat: {}", error.1);
                }
            }
        }

        let pinned = body["pinned"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let limit = if body["max"].is_null() {
            chats.len()
        } else {
            let max = storage::string_coercion(body.get("max"));
            let signed = max.trim_start();
            let digits = signed.strip_prefix(['+', '-']).unwrap_or(signed);
            let suffix = digits.trim_start_matches(|c: char| c.is_ascii_digit());
            let number = signed[..signed.len() - suffix.len()].parse::<isize>();
            match number.map(|n| n.saturating_add_unsigned(pinned.len())) {
                Ok(end) if end < 0 => chats.len().saturating_add_signed(end),
                Ok(end) => end as usize,
                Err(_) => 0,
            }
        };
        let is_pinned = |chat: &RecentChat| {
            pinned.iter().any(|pin| {
                pin["file_name"] == chat.name
                    && (pin.get("avatar").and_then(Value::as_str) == chat.avatar.as_deref()
                        || pin.get("group") == chat.group.as_ref())
            })
        };
        chats.sort_by_cached_key(|chat| std::cmp::Reverse((is_pinned(chat), chat.modified)));
        let mut result = Vec::new();
        for chat in chats.into_iter().take(limit) {
            if let Ok(mut info) = preview(
                &app,
                &chat.file,
                &chat.name,
                storage::truthy(&body["metadata"]),
                &[],
            ) {
                if let Some(avatar) = chat.avatar {
                    info["avatar"] = json!(avatar);
                }
                if let Some(group) = chat.group {
                    info["group"] = group;
                }
                result.push(info);
            }
        }
        Ok(Json(json!(result)))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::text_export;

    #[test]
    fn chat_text_export_uses_display_text_and_skips_system_messages() {
        let chat = br#"{"chat_metadata":{}}
{"name":"User","mes":"Raw","extra":{"display_text":"First\r\nSecond"}}
{"name":"System","is_system":true,"mes":"Hidden"}
{"name":"Assistant","mes":"Last"}"#;
        assert_eq!(
            text_export(chat.as_slice()).unwrap(),
            "User: First\nSecond\n\nAssistant: Last\n\n"
        );
    }
}
