use crate::accounts::Profile;

use std::{
    fs,
    io::{self, BufWriter, Write},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    extract::{Multipart, OriginalUri},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};

use crate::{ApiError, ApiResult, AppState, storage};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/chats/import", post(import))
        .route("/api/chats/group/import", post(import))
}

async fn import(
    Profile(app): Profile,
    OriginalUri(uri): OriginalUri,
    mut multipart: Multipart,
) -> ApiResult<Response> {
    let group = uri.path() == "/api/chats/group/import";
    let (mut avatar, mut format, mut user, mut character) =
        (String::new(), String::new(), String::new(), String::new());
    let mut upload = None;
    while let Some(field) = multipart.next_field().await.map_err(ApiError::internal)? {
        match field.name() {
            Some("avatar") if field.file_name().is_some_and(|name| !name.is_empty()) => {
                upload = Some(field.bytes().await.map_err(ApiError::internal)?);
            }
            Some("avatar_url") => avatar = field.text().await.map_err(ApiError::internal)?,
            Some("file_type") => format = field.text().await.map_err(ApiError::internal)?,
            Some("user_name") => {
                user = storage::sanitize_filename(&field.text().await.map_err(ApiError::internal)?)
            }
            Some("character_name") => {
                character =
                    storage::sanitize_filename(&field.text().await.map_err(ApiError::internal)?)
            }
            _ => {}
        }
    }
    let Some(upload) = upload else {
        return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
    };
    if !group && (avatar.is_empty() || avatar.contains(['/', '\\', '\0'])) {
        return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
    }
    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let result = if group {
            let date = storage::humanized_date_time(SystemTime::now());
            let target = storage::path(
                &app.user_data.profile,
                &["group chats", &format!("{date}.jsonl")],
            )?;
            storage::atomic_write(&target, |writer| import_group(&upload, writer))
                .map(|()| json!({ "res": date }))
        } else {
            let user = if user.is_empty() { "User" } else { &user };
            let character = if character.is_empty() {
                "Character"
            } else {
                &character
            };
            let directory = avatar.replacen(".png", "", 1);
            let path = storage::path(&app.user_data.profile, &["chats", &directory])?;
            import_character_chats(
                &path,
                &format,
                user,
                character,
                &String::from_utf8_lossy(&upload),
            )
            .map(|names| json!({ "res": true, "fileNames": names }))
        };
        if let Err(error) = &result {
            eprintln!("Chat import failed: {error}");
        }
        Ok(Json(result.unwrap_or_else(|_| json!({ "error": true }))).into_response())
    })
    .await
}

fn remove_inject_filters(header: &mut Value) -> bool {
    let Some(injects) = header
        .get_mut("chat_metadata")
        .and_then(|metadata| metadata.get_mut("script_injects"))
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    let mut changed = false;
    for inject in injects.values_mut().filter_map(Value::as_object_mut) {
        changed |= inject.shift_remove("filter").is_some();
    }
    changed
}

fn import_group(upload: &[u8], output: &mut impl Write) -> io::Result<()> {
    let first = upload
        .split(|byte| *byte == b'\n')
        .next()
        .unwrap_or_default();
    if let Ok(mut header) = serde_json::from_slice::<Value>(first)
        && remove_inject_filters(&mut header)
    {
        serde_json::to_writer(&mut *output, &header).map_err(io::Error::other)?;
        return output.write_all(&upload[first.len()..]);
    }
    output.write_all(upload)
}

fn import_character_chats(
    dir: &Path,
    format: &str,
    user: &str,
    character: &str,
    text: &str,
) -> io::Result<Vec<String>> {
    let now = SystemTime::now();
    let root = match format {
        "jsonl" => {
            let name = format!(
                "{character} - {} imported.jsonl",
                storage::humanized_date_time(now)
            );
            let path = storage::safe_path(dir, &[&name])?;
            storage::atomic_write(&path, |writer| import_jsonl(text, writer))?;
            return Ok(vec![name]);
        }
        "json" => serde_json::from_str::<Value>(text).map_err(io::Error::other)?,
        _ => return Err(io::Error::other("Unknown chat format")),
    };
    let mut names = Vec::new();
    let result = if root.get("savedsettings").is_none() && root.get("histories").is_some() {
        let histories = &root["histories"]["histories"];
        if root["histories"].is_null() || !(histories.is_null() || histories.is_array()) {
            return Err(io::Error::other("Invalid CAI histories"));
        }
        histories
            .as_array()
            .into_iter()
            .flatten()
            .try_for_each(|history| {
                let messages = history["msgs"]
                    .as_array()
                    .ok_or_else(|| io::Error::other("Missing CAI messages"))?;
                let name = save_import(dir, character, |writer| {
                    import_cai(messages, user, character, writer)
                })?;
                names.push(name);
                Ok(())
            })
    } else {
        save_import(dir, character, |writer| {
            import_json(&root, user, character, now, writer)
        })
        .map(|name| names.push(name))
    };
    if let Err(error) = result {
        for name in names {
            fs::remove_file(dir.join(name))?;
        }
        return Err(error);
    }
    Ok(names)
}

fn save_import(
    dir: &Path,
    character: &str,
    write: impl FnOnce(&mut BufWriter<&mut fs::File>) -> io::Result<()>,
) -> io::Result<String> {
    fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    {
        let mut writer = BufWriter::new(temp.as_file_mut());
        write(&mut writer)?;
        writer.flush()?;
    }
    temp.as_file().sync_all()?;
    let base = format!(
        "{character} - {} imported",
        storage::humanized_date_time(SystemTime::now())
    );
    for index in 0..1000 {
        let name = if index == 0 {
            format!("{base}.jsonl")
        } else {
            format!("{base} ({index}).jsonl")
        };
        match temp.persist_noclobber(storage::safe_path(dir, &[&name])?) {
            Ok(_) => return Ok(name),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => temp = error.file,
            Err(error) => return Err(error.error),
        }
    }
    Err(io::Error::other("Could not allocate an imported chat name"))
}

fn write_header(output: &mut impl Write) -> io::Result<()> {
    let header = json!({ "chat_metadata": {}, "user_name": "unused", "character_name": "unused" });
    serde_json::to_writer(output, &header).map_err(io::Error::other)
}

fn import_cai(
    messages: &[Value],
    user: &str,
    character: &str,
    output: &mut impl Write,
) -> io::Result<()> {
    write_header(output)?;
    for message in messages {
        let source = message
            .get("src")
            .filter(|src| !src.is_null())
            .ok_or_else(|| io::Error::other("Missing CAI source"))?;
        let name = if storage::truthy(&source["is_human"]) {
            user
        } else {
            character
        };
        let mut record = json!({ "name": name });
        if let Some(human) = source.get("is_human") {
            record["is_user"] = human.clone();
        }
        record["send_date"] = json!(storage::iso_date(SystemTime::now()));
        if let Some(text) = message.get("text") {
            record["mes"] = text.clone();
        }
        record["extra"] = json!({});
        output.write_all(b"\n")?;
        serde_json::to_writer(&mut *output, &record).map_err(io::Error::other)?;
    }
    Ok(())
}

fn import_jsonl(text: &str, output: &mut impl Write) -> io::Result<()> {
    let header = serde_json::from_str::<Value>(text.split('\n').next().unwrap_or_default())
        .map_err(io::Error::other)?;
    if !["user_name", "name", "chat_metadata"]
        .iter()
        .any(|field| header.get(field).is_some())
    {
        return Err(io::Error::other("Invalid JSONL chat header"));
    }
    for (index, line) in text.split('\n').enumerate() {
        if index != 0 {
            output.write_all(b"\n")?;
        }
        let Ok(mut record) = serde_json::from_str::<Value>(line) else {
            output.write_all(line.as_bytes())?;
            continue;
        };
        if !storage::truthy(&record) {
            output.write_all(line.as_bytes())?;
            continue;
        }
        if index == 0 {
            remove_inject_filters(&mut record);
        }
        if let Some(message) = record["mes"]
            .get("message")
            .filter(|value| storage::truthy(value))
        {
            record["mes"] = message.clone();
        }
        if let Some(swipes) = record.get_mut("swipes").and_then(Value::as_array_mut) {
            for swipe in swipes {
                if let Some(message) = swipe.get("message").filter(|value| storage::truthy(value)) {
                    *swipe = message.clone();
                }
            }
        }
        serde_json::to_writer(&mut *output, &record).map_err(io::Error::other)?;
    }
    Ok(())
}

fn import_json(
    root: &Value,
    user: &str,
    character: &str,
    now: SystemTime,
    output: &mut impl Write,
) -> io::Result<()> {
    write_header(output)?;
    let date = storage::iso_date(now);
    let mut message =
        |user: bool, name: &Value, text: Option<&Value>, date: &str| -> io::Result<()> {
            let mut record =
                json!({ "name": name, "is_user": user, "send_date": date, "extra": {} });
            if let Some(text) = text {
                record["mes"] = text.clone();
            }
            output.write_all(b"\n")?;
            serde_json::to_writer(&mut *output, &record).map_err(io::Error::other)
        };
    let (user, character) = (json!(user), json!(character));
    if let Some(settings) = root.get("savedsettings") {
        let user = json!(storage::string_coercion(settings.get("chatname")));
        let opponent = storage::string_coercion(settings.get("chatopponent"));
        let character = json!(opponent.split("||$||").next().unwrap_or_default());
        let actions = root["actions"]
            .as_array()
            .ok_or_else(|| io::Error::other("Missing Kobold Lite actions"))?;
        for action in root
            .get("prompt")
            .filter(|value| storage::truthy(value))
            .into_iter()
            .chain(actions)
        {
            let action = action
                .as_str()
                .ok_or_else(|| io::Error::other("Invalid Kobold Lite action"))?;
            let is_user = action.contains("{{[INPUT]}}");
            let text = action
                .replace("{{[INPUT]}}", "")
                .replace("{{[OUTPUT]}}", "");
            message(
                is_user,
                if is_user { &user } else { &character },
                Some(&json!(text.trim())),
                &date,
            )?;
        }
    } else if let Some(pairs) = root["data_visible"].as_array() {
        for pair in pairs {
            for (index, name) in [(0, &user), (1, &character)] {
                let value = &pair[index];
                if storage::truthy(value) {
                    message(index == 0, name, Some(value), &date)?;
                }
            }
        }
    } else if let Some(messages) = root["messages"].as_array() {
        for record in messages {
            let is_user = storage::truthy(&record["userId"]);
            message(
                is_user,
                if is_user { &user } else { &character },
                record.get("msg"),
                &date,
            )?;
        }
    } else if root["type"] == "risuChat" {
        let messages = root["data"]["message"]
            .as_array()
            .ok_or_else(|| io::Error::other("Missing RisuAI messages"))?;
        for record in messages {
            let is_user = record["role"] == "user";
            let name = record
                .get("name")
                .filter(|value| !value.is_null())
                .unwrap_or(if is_user { &user } else { &character });
            let date = match record.get("time").filter(|value| !value.is_null()) {
                Some(time) => {
                    let time = storage::string_coercion(Some(time));
                    let millis = if time.trim().is_empty() {
                        0.0
                    } else {
                        time.trim().parse::<f64>().map_err(io::Error::other)?
                    };
                    if !millis.is_finite() || millis.abs() > 8_640_000_000_000_000.0 {
                        return Err(io::Error::other("Invalid RisuAI message timestamp"));
                    }
                    let offset = Duration::from_millis(millis.abs() as u64);
                    storage::iso_date(if millis < 0.0 {
                        UNIX_EPOCH - offset
                    } else {
                        UNIX_EPOCH + offset
                    })
                }
                None => date.clone(),
            };
            message(
                is_user,
                name,
                Some(
                    record
                        .get("data")
                        .filter(|value| !value.is_null())
                        .unwrap_or(&json!("")),
                ),
                &date,
            )?;
        }
    } else {
        return Err(io::Error::other("Unknown chat format"));
    }
    Ok(())
}
