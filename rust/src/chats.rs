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
pub struct PreviewCache(HashMap<PathBuf, (u64, SystemTime, Value)>);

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

pub fn chat_path(app: &App, body: &Value, group: bool, key: &str) -> ApiResult<PathBuf> {
    let dir = if group {
        group_dir(app)?
    } else {
        character_dir(app, body)?
    };
    let name = storage::string(body, if group { "id" } else { key })?;
    storage::path(&dir, &[&chat_filename(name)])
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
    let count = for_each_record(file, |index, line| {
        if index > 0 {
            output.push(b',');
        }
        output.extend_from_slice(line.as_bytes());
        Ok(())
    })?;
    if count == 1 {
        return Err(ApiError::internal("Chat contains a header but no messages"));
    }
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
    let (exists, output) = storage::blocking(move || {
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
    .await?;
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
    let mut line = String::new();
    let mut output = String::new();
    while input.read_line(&mut line)? != 0 {
        let record: Value = serde_json::from_str(&line).map_err(io::Error::other)?;
        line.clear();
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

fn check_integrity(path: &Path, incoming: &Value) -> io::Result<bool> {
    let mut file = match File::open(path) {
        Ok(file) => BufReader::new(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(error) => return Err(error),
    };
    let mut line = String::new();
    if file.read_line(&mut line)? == 0 {
        return Ok(true);
    }
    let Ok(header) = serde_json::from_str::<Value>(line.trim_start_matches('\u{feff}')) else {
        return Ok(false);
    };
    if !header.is_object() {
        return Ok(false);
    }
    let slug = &header["chat_metadata"]["integrity"];
    Ok(slug.is_null()
        || slug.as_str() == Some("")
        || slug == &incoming["chat_metadata"]["integrity"])
}

async fn save_chat(
    Profile(app): Profile,
    OriginalUri(uri): OriginalUri,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    let runtime = tokio::runtime::Handle::current();
    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let group = uri.path() == "/api/chats/group/save";
        let file = chat_path(&app, &body, group, "file_name")?;
        let records = body["chat"]
            .as_array()
            .ok_or_else(|| ApiError::bad("The request's body.chat is not an array."))?;
        if !records.iter().all(Value::is_object) {
            return Err(ApiError::bad(
                "The request's body.chat must be an array of objects",
            ));
        }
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
            && !check_integrity(&file, records.first().unwrap_or(&Value::Null))?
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
        Ok(Json(json!({ "ok": true })))
    })
    .await
}

async fn delete_chat(
    Profile(app): Profile,
    OriginalUri(uri): OriginalUri,
    Json(body): Json<Value>,
) -> ApiResult<Json<Value>> {
    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let file = chat_path(
            &app,
            &body,
            uri.path() == "/api/chats/group/delete",
            "chatfile",
        )?;
        fs::remove_file(&file).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                ApiError::bad("Chat does not exist")
            } else {
                error.into()
            }
        })?;
        app.user_data.previews.blocking_lock().0.remove(&file);
        Ok(Json(json!({ "ok": true })))
    })
    .await
}

async fn rename_chat(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let group = body["is_group"] == true;
        let dir = if group {
            group_dir(&app)?
        } else {
            character_dir(&app, &body)?
        };
        let old = chat_filename(storage::string(&body, "original_file")?);
        let new = chat_filename(storage::string(&body, "renamed_file")?);
        let from = storage::path(&dir, &[&old])?;
        let to = storage::path(&dir, &[&new])?;
        if !from.is_file() || to.exists() {
            return Err(ApiError::bad(
                "Source chat missing or destination already exists",
            ));
        }
        fs::rename(&from, &to)?;
        let mut cache = app.user_data.previews.blocking_lock();
        cache.0.remove(&from);
        cache.0.remove(&to);
        Ok(Json(
            json!({ "ok": true, "sanitizedFileName": basename(&new) }),
        ))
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
    let modified = stat.modified()?;
    let cacheable = query.is_empty() && !with_metadata;
    if cacheable
        && let Some((size, date, data)) = app.user_data.previews.blocking_lock().0.get(file)
        && *size == stat.len()
        && *date == modified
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

    let mut info = json!({
        "match": count > 0 && unmatched.is_empty(),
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
    if count > 0 {
        let last = String::from_utf8_lossy(&last);
        let last = serde_json::from_str::<Value>(last.trim_start_matches('\u{feff}'))
            .unwrap_or(Value::Null);
        let valid = last["name"].as_str().is_some_and(|s| !s.is_empty())
            || last["character_name"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
            || last["chat_metadata"].is_object();
        info["chat_items"] = json!(count.saturating_sub(if valid { 1 } else { 2 }));
        info["mes"] = json!(
            last["mes"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("[The message is empty]")
        );
        if valid {
            info["last_mes"] = if last["send_date"].is_null() || last["send_date"] == "" {
                json!(storage::iso_date(modified))
            } else {
                last["send_date"].clone()
            };
        }
    }

    if cacheable && info["mes"].as_str().is_some_and(|text| text.len() <= 4096) {
        let mut cache = app.user_data.previews.blocking_lock();
        if cache.0.len() >= 256 {
            cache.0.clear();
        }
        cache
            .0
            .insert(file.to_owned(), (stat.len(), modified, info.clone()));
    }
    Ok(info)
}

async fn list_chats(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    storage::blocking(move || {
        let dir = character_dir(&app, &body)?;
        if !dir.is_dir() {
            return Ok(Json(json!({ "error": true })));
        }
        let mut output = Vec::new();
        for name in storage::list(&dir, "jsonl")? {
            if body["simple"] == true {
                output.push(json!({ "file_name": name, "file_id": basename(&name) }));
            } else if let Ok(value) =
                preview(&app, &dir.join(&name), &name, body["metadata"] == true, &[])
            {
                output.push(value);
            }
        }
        Ok(Json(json!(output)))
    })
    .await
}

async fn group_info(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    storage::blocking(move || {
        let file = chat_path(&app, &body, true, "id")?;
        let name = chat_filename(storage::string(&body, "id")?);
        match preview(&app, &file, &name, false, &[]) {
            Ok(value) => Ok(Json(value)),
            Err(ApiError(StatusCode::NOT_FOUND, _)) => Ok(Json(json!({ "match": false }))),
            Err(error) => Err(error),
        }
    })
    .await
}

async fn search_chats(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    storage::blocking(move || {
        let query = body["query"].as_str().unwrap_or_default().to_lowercase();
        let terms: Vec<_> = query.split_whitespace().collect();
        let (dir, files) = if let Some(id) = body["group_id"].as_str().filter(|id| !id.is_empty()) {
            let group_file =
                storage::path(&app.user_data.profile, &["groups", &format!("{id}.json")])?;
            let group: Value = match storage::read_json(&group_file) {
                Ok(group) => group,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(Json(json!([])));
                }
                Err(error) => return Err(error.into()),
            };
            let files: Vec<_> = group["chats"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(chat_filename)
                .collect();
            (group_dir(&app)?, files)
        } else {
            let dir = character_dir(&app, &body)?;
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
            let path = storage::path(&dir, &[avatar.strip_suffix(".png").unwrap_or(&avatar)])?;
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
            for chat in group["chats"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if let Err(error) = collect_recent(
                    &mut chats,
                    &group_chats,
                    chat_filename(chat),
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
        let limit = body["max"]
            .as_u64()
            .and_then(|max| usize::try_from(max).ok())
            .unwrap_or(usize::MAX)
            .saturating_add(pinned.len());
        let is_pinned = |chat: &RecentChat| {
            pinned.iter().any(|pin| {
                pin["file_name"] == chat.name
                    && (chat
                        .avatar
                        .as_deref()
                        .is_some_and(|avatar| pin["avatar"] == avatar)
                        || chat
                            .group
                            .as_ref()
                            .is_some_and(|group| pin["group"] == *group))
            })
        };
        chats.sort_by_cached_key(|chat| std::cmp::Reverse((is_pinned(chat), chat.modified)));
        let mut result = Vec::new();
        for chat in chats.into_iter().take(limit) {
            if let Ok(mut info) =
                preview(&app, &chat.file, &chat.name, body["metadata"] == true, &[])
            {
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
