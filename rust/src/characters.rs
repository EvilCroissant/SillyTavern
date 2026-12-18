use crate::accounts::Profile;

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, BufReader, Read, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    extract::{FromRequest, Multipart, OriginalUri, Request},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use image::{ImageReader, imageops::FilterType};
use serde_json::{Map, Value, json};

use crate::{ApiError, ApiResult, App, AppState, storage};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/characters/create", post(create))
        .route("/api/characters/rename", post(rename))
        .route("/api/characters/delete", post(delete))
        .route("/api/characters/all", post(list))
        .route("/api/characters/get", post(get))
        .route("/api/characters/edit", post(edit))
        .route("/api/characters/edit-avatar", post(edit_avatar))
        .route("/api/characters/edit-attribute", post(edit_attribute))
        .route("/api/characters/merge-attributes", post(merge_attributes))
        .route("/api/characters/duplicate", post(duplicate))
        .route("/api/characters/export", post(export))
}

pub(crate) fn card_from_form(form: &Value, directories: &Path, timestamp: SystemTime) -> Value {
    let field = |key: &str| {
        form.get(key)
            .filter(|value| storage::truthy(value))
            .cloned()
            .unwrap_or(json!(""))
    };
    let name = storage::sanitize_filename(form["ch_name"].as_str().unwrap_or_default());
    let mut card = serde_json::from_str::<Value>(form["json_data"].as_str().unwrap_or_default())
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}));
    card.as_object_mut().unwrap().remove("json_data");

    card["name"] = json!(name);
    for name in [
        "description",
        "personality",
        "scenario",
        "first_mes",
        "mes_example",
    ] {
        card[name] = field(name);
    }
    card["creatorcomment"] = field("creator_notes");
    card["avatar"] = json!("none");
    card["chat"] = json!(format!(
        "{} - {}",
        name,
        storage::humanized_date_time(timestamp)
    ));
    card["fav"] =
        json!(storage::string_coercion(form.get("fav")) == "true" && !form["fav"].is_boolean());
    let talkativeness = form
        .get("talkativeness")
        .filter(|value| storage::truthy(value))
        .cloned()
        .unwrap_or(json!(0.5));
    card["talkativeness"] = talkativeness.clone();
    let tags: Vec<_> = match &form["tags"] {
        Value::Array(tags) => tags.clone(),
        Value::String(tags) => tags
            .split(',')
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .map(|tag| json!(tag))
            .collect(),
        _ => Vec::new(),
    };
    card["tags"] = json!(tags);
    card["spec"] = json!("chara_card_v2");
    card["spec_version"] = json!("2.0");
    if !card["data"].is_object() {
        card["data"] = json!({});
    }
    if !card["data"]["extensions"].is_object() {
        card["data"]["extensions"] = json!({});
    }
    card["data"]["name"] = json!(name);
    for field in [
        "description",
        "personality",
        "scenario",
        "first_mes",
        "mes_example",
    ] {
        card["data"][field] = card[field].clone();
    }
    for name in [
        "creator_notes",
        "creator",
        "character_version",
        "system_prompt",
        "post_history_instructions",
    ] {
        card["data"][name] = field(name);
    }
    let alternate_greetings = match &form["alternate_greetings"] {
        Value::Array(values) => values.clone(),
        Value::String(value) => vec![json!(value)],
        _ => Vec::new(),
    };
    card["data"]["alternate_greetings"] = json!(alternate_greetings);
    card["data"]["tags"] = json!(tags);
    card["data"]["extensions"]["fav"] = card["fav"].clone();
    card["data"]["extensions"]["talkativeness"] = talkativeness;
    card["data"]["extensions"]["world"] = field("world");
    let depth = match form.get("depth_prompt_depth") {
        Some(Value::Null | Value::Bool(false)) => 0.0,
        Some(Value::Bool(true)) => 1.0,
        Some(value) => {
            let text = storage::string_coercion(Some(value));
            let text = text.trim();
            if text.is_empty() {
                0.0
            } else {
                text.parse().unwrap_or(4.0)
            }
        }
        None => 4.0,
    };
    card["data"]["extensions"]["depth_prompt"] = json!({
        "prompt": form.get("depth_prompt_prompt").filter(|value| !value.is_null()).cloned().unwrap_or(json!("")),
        "depth": depth,
        "role": form.get("depth_prompt_role").filter(|value| !value.is_null()).cloned().unwrap_or(json!("system")),
    });
    if let Ok(Value::Object(extensions)) =
        serde_json::from_str::<Value>(form["extensions"].as_str().unwrap_or_default())
    {
        merge_json(&mut card["data"]["extensions"], &Value::Object(extensions));
    }
    if let Some(world_name) = form["world"].as_str().filter(|name| !name.is_empty())
        && let Ok(world_path) = storage::path(
            directories,
            &[
                "worlds",
                &storage::sanitize_filename(&format!("{world_name}.json")),
            ],
        )
        && let Ok(world) = storage::read_json::<Value>(&world_path)
        && world["entries"].is_object()
    {
        let entries = world["entries"].as_object().unwrap().iter().map(|(id, entry)| json!({
                    "id": id.parse::<u64>().unwrap_or_default(),
                    "keys": entry["key"].as_array().cloned().unwrap_or_default(),
                    "content": entry["content"].as_str().unwrap_or_default(),
                    "extensions": {},
                    "enabled": entry["disable"] != true,
                    "insertion_order": entry["insertion_order"].as_u64().unwrap_or_default(),
                    "name": entry["comment"].as_str().unwrap_or_default(),
                    "priority": entry["insertion_order"].as_u64().unwrap_or_default(),
                    "selective": entry["selective"].as_bool().unwrap_or(false),
                    "secondary_keys": entry["keysecondary"].as_array().cloned().unwrap_or_default(),
                    "constant": entry["constant"].as_bool().unwrap_or(false),
                    "position": if entry["position"].as_u64().unwrap_or_default() == 1 { "after_char" } else { "before_char" },
                    "exclude_recursion": false,
                    "probability": entry["probability"].as_u64().unwrap_or(100),
                    "useProbability": entry["useProbability"].as_bool().unwrap_or(false),
        })).collect::<Vec<_>>();
        card["data"]["character_book"] = json!({ "name": world_name, "entries": entries });
    }
    card
}

fn merge_json(target: &mut Value, incoming: &Value) {
    match (target.as_object_mut(), incoming.as_object()) {
        (Some(target), Some(incoming)) => {
            for (key, value) in incoming {
                if target.get(key).is_some_and(Value::is_object) && value.is_object() {
                    merge_json(target.get_mut(key).unwrap(), value);
                } else {
                    target.insert(key.clone(), value.clone());
                }
            }
        }
        _ => *target = incoming.clone(),
    }
}

pub(crate) fn image_png(bytes: &[u8], crop: Option<&Value>) -> io::Result<Vec<u8>> {
    let image = ImageReader::new(io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(io::Error::other)?
        .decode()
        .map_err(io::Error::other)?;
    let image = if let Some(crop) = crop
        && ["x", "y", "width", "height"]
            .iter()
            .all(|key| crop[key].as_u64().is_some())
    {
        let x = crop["x"].as_u64().unwrap() as u32;
        let y = crop["y"].as_u64().unwrap() as u32;
        let width = crop["width"].as_u64().unwrap() as u32;
        let height = crop["height"].as_u64().unwrap() as u32;
        if width == 0
            || height == 0
            || x.saturating_add(width) > image.width()
            || y.saturating_add(height) > image.height()
        {
            return Err(invalid("Crop rectangle is outside the uploaded image"));
        }
        let image = image.crop_imm(x, y, width, height);
        if crop["want_resize"] == true {
            image.resize_to_fill(512, 768, FilterType::Triangle)
        } else {
            image
        }
    } else {
        image
    };
    let mut png = std::io::Cursor::new(Vec::new());
    image
        .write_to(&mut png, image::ImageFormat::Png)
        .map_err(io::Error::other)?;
    Ok(png.into_inner())
}

fn image_with_card(bytes: &[u8], crop: Option<&Value>, card: &Value) -> io::Result<Vec<u8>> {
    let png = image_png(bytes, crop)?;
    let mut output = Vec::with_capacity(png.len());
    write_card_png(&mut png.as_slice(), &mut output, card)?;
    Ok(output)
}

pub(crate) async fn character_form(
    request: Request,
    state: &AppState,
) -> ApiResult<(Value, Option<Vec<u8>>)> {
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if content_type.starts_with("application/json") {
        let Json(value) = Json::<Value>::from_request(request, state)
            .await
            .map_err(|_| ApiError::bad("Invalid character form"))?;
        if !value.is_object() {
            return Err(ApiError::bad("Invalid character form"));
        }
        return Ok((value, None));
    }
    if !content_type.starts_with("multipart/form-data") {
        return Err(ApiError::bad("Invalid character form"));
    }
    let mut multipart = Multipart::from_request(request, state)
        .await
        .map_err(|_| ApiError::bad("Invalid character form"))?;
    let mut form = Map::new();
    let mut greetings = Vec::new();
    let mut avatar = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|_| ApiError::bad("Invalid character form"))?
    {
        let name = field
            .name()
            .ok_or_else(|| ApiError::bad("Form field has no name"))?
            .to_owned();
        if name == "avatar" {
            if field.file_name().is_some_and(|name| !name.is_empty()) {
                avatar = Some(
                    field
                        .bytes()
                        .await
                        .map_err(|_| ApiError::bad("Invalid character avatar"))?
                        .to_vec(),
                );
            } else {
                let _ = field
                    .bytes()
                    .await
                    .map_err(|_| ApiError::bad("Invalid character form"))?;
            }
            continue;
        }
        let text = field
            .text()
            .await
            .map_err(|_| ApiError::bad("Invalid character form text"))?;
        if name == "alternate_greetings" {
            greetings.push(Value::String(text));
        } else {
            form.insert(name, Value::String(text));
        }
    }
    if !greetings.is_empty() {
        form.insert("alternate_greetings".into(), Value::Array(greetings));
    }
    Ok((Value::Object(form), avatar))
}

pub(crate) fn crop_query(uri: &axum::http::Uri) -> Option<Value> {
    let value = url::form_urlencoded::parse(uri.query()?.as_bytes())
        .find(|(key, _)| key == "crop")?
        .1;
    serde_json::from_str(&value).ok()
}

pub(crate) fn unique_character_name(directory: &Path, name: &str) -> ApiResult<String> {
    let base = storage::sanitize_filename(name);
    if base.is_empty() {
        return Ok(base);
    }
    for index in 0..10_000 {
        let candidate = if index == 0 {
            base.clone()
        } else {
            format!("{base}{index}")
        };
        if !storage::path(directory, &["characters", &format!("{candidate}.png")])?.exists() {
            return Ok(candidate);
        }
    }
    Err(ApiError::internal(
        "Could not find an available character filename",
    ))
}

pub(crate) fn chats_folder(avatar: &str) -> Option<String> {
    if avatar != storage::sanitize_filename(avatar) {
        return None;
    }
    let folder = storage::sanitize_filename(&avatar.replacen(".png", "", 1));
    (!folder.is_empty()).then_some(folder)
}

fn validate_character_filename(value: &str) -> Result<(), ApiError> {
    if value.contains(['/', '\\', '\0']) || matches!(value, "." | "..") {
        return Err(ApiError::bad("Invalid character filename"));
    }
    Ok(())
}

fn response_text(value: String) -> Response {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        )],
        value,
    )
        .into_response()
}

async fn create(
    Profile(app): Profile,
    OriginalUri(uri): OriginalUri,
    request: Request,
) -> ApiResult<Response> {
    let (form, avatar) = character_form(request, &app).await?;
    storage::blocking(move || {
        let time = SystemTime::now();
        let Some(name) = form["ch_name"].as_str() else {
            return Ok((StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response());
        };
        let explicit = storage::truthy(&form["file_name"]);
        let requested = if explicit {
            form["file_name"].as_str().unwrap_or_default()
        } else {
            name
        };
        if explicit
            && (requested.contains(['/', '\0']) || (cfg!(windows) && requested.contains('\\')))
        {
            return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
        }
        let name = storage::sanitize_filename(requested);
        if name.is_empty() {
            return Ok((
                StatusCode::BAD_REQUEST,
                axum::response::Html("Error: invalid name."),
            )
                .into_response());
        }
        let card = card_from_form(&form, &app.user_data.profile, time);
        let crop = crop_query(&uri);
        let input = avatar
            .as_deref()
            .filter(|bytes| !bytes.is_empty())
            .unwrap_or(include_bytes!("../../public/img/ai4.png"));
        let image = image_with_card(input, crop.as_ref(), &card)
            .or_else(|_| image_with_card(include_bytes!("../../public/img/ai4.png"), None, &card))
            .map_err(ApiError::internal)?;
        let _lock = app.user_data.writes.blocking_lock();
        let filename = if explicit {
            name
        } else {
            unique_character_name(&app.user_data.profile, &name)?
        };
        let chat_dir = storage::path(&app.user_data.profile, &["chats", &filename])?;
        let target = storage::path(
            &app.user_data.profile,
            &["characters", &format!("{filename}.png")],
        )?;
        let chats_existed = chat_dir.exists();
        fs::create_dir_all(&chat_dir)?;
        let result = storage::atomic_write(&target, |writer| writer.write_all(&image));
        if result.is_err() && !chats_existed {
            let _ = fs::remove_dir(&chat_dir);
        }
        result.map_err(ApiError::internal)?;
        Ok(response_text(format!("{filename}.png")))
    })
    .await
}

fn copy_directory(source: &Path, target: &Path) -> io::Result<()> {
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let destination = target.join(entry.file_name());
        if file_type.is_dir() {
            copy_directory(&entry.path(), &destination)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), destination)?;
        } else {
            return Err(io::Error::other(
                "Unsupported file type in character chat directory",
            ));
        }
    }
    Ok(())
}

async fn rename(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Response> {
    let old_avatar = body["avatar_url"].as_str().unwrap_or_default().to_owned();
    let name = storage::sanitize_filename(body["new_name"].as_str().unwrap_or_default());
    let Some(old_name) = chats_folder(&old_avatar).filter(|_| !name.is_empty()) else {
        return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
    };
    let renamed = storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let old_path = storage::path(&app.user_data.profile, &["characters", &old_avatar])?;
        let old_card: Value =
            serde_json::from_str(&metadata(&old_path)?).map_err(ApiError::internal)?;
        let filename = unique_character_name(&app.user_data.profile, &name)?;
        let mut card = old_card;
        card["name"] = json!(name);
        card["data"]["name"] = json!(name);
        card["spec"] = json!("chara_card_v2");
        card["spec_version"] = json!("2.0");

        let image = fs::read(&old_path)?;
        let new_image = image_with_card(&image, None, &card).map_err(ApiError::internal)?;
        let new_path = storage::path(
            &app.user_data.profile,
            &["characters", &format!("{filename}.png")],
        )?;
        let old_chats = storage::path(&app.user_data.profile, &["chats", &old_name])?;
        let new_chats = storage::path(&app.user_data.profile, &["chats", &filename])?;
        storage::atomic_write(&new_path, |writer| writer.write_all(&new_image))?;
        if old_chats.exists() && !new_chats.exists() {
            copy_directory(&old_chats, &new_chats)?;
            fs::remove_dir_all(&old_chats)?;
        }
        fs::remove_file(old_path)?;
        Ok(Json(json!({ "avatar": format!("{filename}.png") })))
    })
    .await;
    Ok(match renamed {
        Ok(value) => value.into_response(),
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
    })
}

async fn delete(
    Profile(app): Profile,
    Json(body): Json<Value>,
) -> ApiResult<(StatusCode, &'static str)> {
    let avatar = body["avatar_url"].as_str().unwrap_or_default().to_owned();
    if avatar.is_empty() || avatar.contains(['/', '\0']) || (cfg!(windows) && avatar.contains('\\'))
    {
        return Ok((StatusCode::BAD_REQUEST, "Bad Request"));
    }
    let Some(name) = chats_folder(&avatar) else {
        return Ok((StatusCode::FORBIDDEN, "Forbidden"));
    };
    let delete_chats = body["delete_chats"] == true || body["delete_chats"] == 1;
    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let file = storage::path(&app.user_data.profile, &["characters", &avatar])?;
        if !file.exists() {
            return Ok((StatusCode::BAD_REQUEST, "Bad Request"));
        }
        let chats = storage::path(&app.user_data.profile, &["chats", &name])?;
        fs::remove_file(file)?;
        let thumbnail = storage::path(&app.user_data.profile, &["thumbnails", "avatar", &avatar])?;
        if let Err(error) = fs::remove_file(thumbnail)
            && error.kind() != io::ErrorKind::NotFound
        {
            eprintln!("Could not remove thumbnail after deleting character: {error}");
        }
        if delete_chats {
            match fs::remove_dir_all(chats) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(ApiError::internal(error)),
            }
        }
        Ok((StatusCode::OK, "OK"))
    })
    .await
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn metadata(file: &Path) -> io::Result<String> {
    png_metadata(BufReader::new(File::open(file)?))
}

pub(crate) fn png_metadata(mut reader: impl Read) -> io::Result<String> {
    let mut signature = [0; 8];
    reader.read_exact(&mut signature)?;
    if &signature != b"\x89PNG\r\n\x1a\n" {
        return Err(invalid("Invalid character PNG signature"));
    }

    let mut scratch = vec![0; 64 * 1024];
    let mut chara = None;
    let mut ccv3 = None;
    let mut first = true;
    loop {
        let mut header = [0; 8];
        reader.read_exact(&mut header)?;
        let mut remaining = u32::from_be_bytes(header[..4].try_into().unwrap()) as usize;
        let kind = &header[4..];
        if first && kind != b"IHDR" {
            return Err(invalid("Invalid character PNG header"));
        }
        first = false;
        let mut crc = crc32fast::Hasher::new();
        crc.update(kind);
        let mut text = None;
        if kind == b"tEXt" && remaining > 0 {
            let prefix_len = remaining.min(6);
            reader.read_exact(&mut scratch[..prefix_len])?;
            crc.update(&scratch[..prefix_len]);
            remaining -= prefix_len;
            let name = scratch[..prefix_len]
                .split(|byte| *byte == 0)
                .next()
                .unwrap();
            let keyword_end = name.len();
            if keyword_end < prefix_len
                && (name.eq_ignore_ascii_case(b"chara") || name.eq_ignore_ascii_case(b"ccv3"))
            {
                if remaining > 64 * 1024 * 1024 {
                    return Err(invalid("Character metadata exceeds the supported size"));
                }
                let v3 = name.eq_ignore_ascii_case(b"ccv3");
                let mut encoded = scratch[keyword_end + 1..prefix_len].to_vec();
                encoded.resize(encoded.len() + remaining, 0);
                let start = encoded.len() - remaining;
                reader.read_exact(&mut encoded[start..])?;
                crc.update(&encoded[start..]);
                remaining = 0;
                text = Some((v3, encoded));
            }
        }
        while remaining != 0 {
            let len = remaining.min(scratch.len());
            reader.read_exact(&mut scratch[..len])?;
            crc.update(&scratch[..len]);
            remaining -= len;
        }
        let mut checksum = [0; 4];
        reader.read_exact(&mut checksum)?;
        if crc.finalize() != u32::from_be_bytes(checksum) {
            return Err(invalid("Invalid character PNG checksum"));
        }
        if let Some((v3, encoded)) = text {
            if v3 {
                ccv3.get_or_insert(encoded);
            } else {
                chara.get_or_insert(encoded);
            }
        }
        if kind == b"IEND" {
            let encoded = ccv3
                .or(chara)
                .ok_or_else(|| invalid("Character PNG has no metadata"))?;
            let decoded = STANDARD.decode(encoded).map_err(io::Error::other)?;
            return String::from_utf8(decoded).map_err(io::Error::other);
        }
    }
}

fn project_card(card: &mut Value) {
    if card.get("spec").is_some() {
        project_spec(card);
        return;
    }
    let fields = [
        "name",
        "description",
        "personality",
        "scenario",
        "first_mes",
        "mes_example",
        "tags",
    ];
    if card["data"].is_object() {
        for field in fields {
            if let Some(value) = card["data"].get(field) {
                card[field] = value.clone();
            }
        }
        card["fav"] = card["data"]["extensions"]
            .get("fav")
            .cloned()
            .unwrap_or(json!(false));
        card["talkativeness"] = card["data"]["extensions"]
            .get("talkativeness")
            .cloned()
            .unwrap_or(json!(0.5));
    } else {
        let mut data = json!({
            "creator_notes": card["creatorcomment"].as_str().unwrap_or_default(),
            "creator": card["creator"].as_str().unwrap_or_default(),
            "extensions": { "fav": card["fav"].as_bool().unwrap_or(false), "talkativeness": card["talkativeness"].as_f64().unwrap_or(0.5) },
            "alternate_greetings": [],
        });
        for field in fields {
            data[field] = card.get(field).cloned().unwrap_or_else(|| {
                if field == "tags" {
                    json!([])
                } else {
                    json!("")
                }
            });
        }
        card["spec"] = json!("chara_card_v2");
        card["spec_version"] = json!("2.0");
        card["data"] = data;
    }
}

pub(crate) fn project_spec(card: &mut Value) {
    if card.get("data").is_none() {
        return;
    }
    let Some(fields) = card.as_object_mut() else {
        return;
    };
    fields.shift_remove("json_data");
    for field in [
        "name",
        "description",
        "personality",
        "scenario",
        "first_mes",
        "mes_example",
        "tags",
    ] {
        if let Some(value) = fields["data"].get(field).cloned() {
            fields.insert(field.to_owned(), value);
        }
    }
    for field in ["talkativeness", "fav"] {
        if let Some(value) = fields["data"]["extensions"].get(field).cloned() {
            fields.insert(field.to_owned(), value);
        } else {
            fields.shift_remove(field);
        }
    }
}

#[derive(Default)]
pub struct SummaryCache {
    entries: HashMap<String, (String, Vec<u8>)>,
    bytes: usize,
}

impl SummaryCache {
    fn read(&self, avatar: &str, stamp: &str) -> Option<Value> {
        let (cached, bytes) = self.entries.get(avatar)?;
        if cached != stamp {
            return None;
        }
        serde_json::from_slice(bytes).ok()
    }

    fn insert(&mut self, avatar: &str, stamp: String, summary: &Value, capacity: usize) {
        if let Some((_, previous)) = self.entries.remove(avatar) {
            self.bytes -= previous.len();
        }
        let Ok(bytes) = serde_json::to_vec(summary) else {
            return;
        };
        if self.bytes + bytes.len() <= capacity {
            self.bytes += bytes.len();
            self.entries.insert(avatar.to_owned(), (stamp, bytes));
        }
    }
}

fn summary_stamp(_file: &Path, stat: &fs::Metadata) -> Option<String> {
    let stamp = crate::catalog::file_stamp(stat);
    // NTFS can preserve the previous file's creation time when replacing a card.
    #[cfg(windows)]
    let stamp = {
        let info = winapi_util::file::information(File::open(_file).ok()?).ok()?;
        format!(
            "{stamp}:{}:{}",
            info.volume_serial_number(),
            info.file_index()
        )
    };
    Some(stamp)
}

fn character(app: &App, avatar: &str, summary_capacity: Option<usize>) -> ApiResult<Value> {
    if !avatar.ends_with(".png") {
        return Err(ApiError::bad("Invalid character avatar"));
    }
    let file = storage::path(&app.user_data.profile, &["characters", avatar])?;
    let stat = fs::metadata(&file)?;
    let mut card = if let Some(capacity) = summary_capacity.filter(|size| *size > 0)
        && let Some(stamp) = summary_stamp(&file, &stat)
    {
        let cache = || {
            app.user_data
                .summaries
                .lock()
                .unwrap_or_else(|e| e.into_inner())
        };
        let cached = cache().read(avatar, &stamp);
        if let Some(summary) = cached {
            summary
        } else {
            let summary = card_fields(&file, avatar, &stat, true)?;
            cache().insert(avatar, stamp, &summary, capacity);
            summary
        }
    } else {
        card_fields(&file, avatar, &stat, summary_capacity.is_some())?
    };
    // Chat files can change independently of the PNG.
    let dir = storage::path(
        &app.user_data.profile,
        &["chats", avatar.trim_end_matches(".png")],
    )?;
    let (size, last) = chat_stats(
        &dir,
        storage::list(&dir, "jsonl")?.iter().map(String::as_str),
    )?;
    card["date_last_chat"] = json!(last);
    card["chat_size"] = json!(size);
    Ok(card)
}

fn card_fields(file: &Path, avatar: &str, stat: &fs::Metadata, shallow: bool) -> ApiResult<Value> {
    let raw = metadata(file)?;
    let mut card: Value = serde_json::from_str(&raw).map_err(ApiError::internal)?;
    if !card.is_object() {
        return Err(ApiError::internal(
            "Character metadata must be a JSON object",
        ));
    }

    project_card(&mut card);
    let added = character_date_added(stat);
    if !storage::truthy(&card["create_date"]) {
        let time = UNIX_EPOCH + std::time::Duration::from_millis(added.round() as u64);
        card["create_date"] = json!(storage::iso_date(time));
    }
    if card["chat"].is_null() {
        let timestamp = storage::humanized_date_time(SystemTime::now());
        card["chat"] = json!(format!(
            "{} - {timestamp}",
            card["name"].as_str().unwrap_or_default()
        ));
    }
    card["avatar"] = json!(avatar);
    if !shallow {
        card["json_data"] = json!(raw);
    }
    card["date_added"] = json!(added);
    card["data_size"] = json!(
        card["data"]
            .as_object()
            .map(|data| {
                data.values()
                    .map(|value| storage::string_coercion(Some(value)).encode_utf16().count())
                    .sum::<usize>()
            })
            .unwrap_or_default()
    );
    Ok(if shallow {
        shallow_character(&card)
    } else {
        card
    })
}

#[cfg(unix)]
fn character_date_added(stat: &fs::Metadata) -> f64 {
    use std::os::unix::fs::MetadataExt;
    stat.ctime() as f64 * 1000.0 + stat.ctime_nsec() as f64 / 1_000_000.0
}

#[cfg(not(unix))]
fn character_date_added(stat: &fs::Metadata) -> f64 {
    storage::millis(
        stat.created()
            .or_else(|_| stat.modified())
            .unwrap_or(UNIX_EPOCH),
    ) as f64
}

pub fn chat_stats<'a>(dir: &Path, names: impl Iterator<Item = &'a str>) -> ApiResult<(u64, u64)> {
    let mut size = 0;
    let mut last = 0;
    for name in names {
        let path = storage::path(dir, &[name])?;
        match fs::metadata(path) {
            Ok(stat) if stat.is_file() => {
                size += stat.len();
                last = last.max(storage::millis(stat.modified()?));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok((size, last))
}

async fn get(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Response> {
    let Some(avatar) = body
        .get("avatar_url")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "Internal Server Error",
        )
            .into_response());
    };
    if avatar.contains(['/', '\0']) {
        return Ok((
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "Bad Request",
        )
            .into_response());
    }
    let file = storage::path(&app.user_data.profile, &["characters", &avatar])?;
    if !file.is_file() {
        return Ok((
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            "Not Found",
        )
            .into_response());
    }
    storage::blocking(move || character(&app, &avatar, None))
        .await
        .map(|card| Json(card).into_response())
}

fn shallow_character(card: &Value) -> Value {
    json!({
        "shallow": true,
        "name": card["name"],
        "avatar": card["avatar"],
        "chat": card["chat"],
        "fav": card["fav"],
        "date_added": card["date_added"],
        "create_date": card["create_date"],
        "date_last_chat": card["date_last_chat"],
        "chat_size": card["chat_size"],
        "data_size": card["data_size"],
        "tags": card["tags"],
        "data": {
            "name": card["data"].get("name").cloned().unwrap_or(json!("")),
            "character_version": card["data"].get("character_version").cloned().unwrap_or(json!("")),
            "creator": card["data"].get("creator").cloned().unwrap_or(json!("")),
            "creator_notes": card["data"].get("creator_notes").cloned().unwrap_or(json!("")),
            "tags": card["data"].get("tags").cloned().unwrap_or(json!([])),
            "extensions": {
                "fav": card["data"]["extensions"].get("fav").cloned().unwrap_or(json!(false)),
                "world": card["data"]["extensions"].get("world").cloned().unwrap_or(json!("")),
            }
        }
    })
}

async fn list(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    storage::blocking(move || {
        let dir = storage::path(&app.user_data.profile, &["characters"])?;
        let shallow =
            crate::catalog::config_bool(&app.config, "performance.lazyLoadCharacters", false);
        let capacity = shallow.then(|| {
            let configured = crate::catalog::config_json(
                &app.config,
                "performance.memoryCacheCapacity",
                json!("100mb"),
            );
            crate::catalog::bytes_value(&configured) as usize
        });
        let bootstrap = crate::catalog::character_bootstrap(&app);
        let priority = bootstrap
            .then(|| body["priorityAvatars"].as_array())
            .flatten();
        let excluded = bootstrap
            .then(|| body["excludeAvatars"].as_array())
            .flatten();
        let mut cards = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !name.ends_with(".png") {
                continue;
            }
            let listed = |items: &[Value]| items.iter().any(|entry| entry.as_str() == Some(&name));
            if priority.is_some_and(|items| !listed(items))
                || excluded.is_some_and(|items| listed(items))
            {
                continue;
            }
            if let Ok(card) = character(&app, &name, capacity)
                && card["name"].as_str().is_some_and(|name| !name.is_empty())
            {
                cards.push(card);
            }
        }
        Ok(Json(Value::Array(cards)))
    })
    .await
}

fn write_text_chunk(output: &mut impl Write, keyword: &[u8], data: &Value) -> io::Result<()> {
    let encoded = STANDARD.encode(serde_json::to_vec(data).map_err(io::Error::other)?);
    let len = u32::try_from(keyword.len() + 1 + encoded.len()).map_err(io::Error::other)?;
    output.write_all(&len.to_be_bytes())?;
    output.write_all(b"tEXt")?;
    output.write_all(keyword)?;
    output.write_all(&[0])?;
    output.write_all(encoded.as_bytes())?;
    let mut checksum = crc32fast::Hasher::new();
    checksum.update(b"tEXt");
    checksum.update(keyword);
    checksum.update(&[0]);
    checksum.update(encoded.as_bytes());
    output.write_all(&checksum.finalize().to_be_bytes())
}

fn replace_metadata(path: &Path, card: &Value) -> io::Result<()> {
    let mut input = BufReader::new(File::open(path)?);
    storage::atomic_write(path, |output| write_card_png(&mut input, output, card))
}

pub(crate) fn write_card_png(
    input: &mut impl Read,
    output: &mut impl Write,
    card: &Value,
) -> io::Result<()> {
    let mut signature = [0; 8];
    input.read_exact(&mut signature)?;
    if &signature != b"\x89PNG\r\n\x1a\n" {
        return Err(invalid("Invalid character PNG signature"));
    }
    output.write_all(&signature)?;
    loop {
        let mut chunk = [0; 8];
        input.read_exact(&mut chunk)?;
        let len = u32::from_be_bytes(chunk[..4].try_into().unwrap());
        let kind = &chunk[4..];
        let mut prefix = [0; 6];
        let prefix_len = if kind == b"tEXt" {
            (len as usize).min(prefix.len())
        } else {
            0
        };
        input.read_exact(&mut prefix[..prefix_len])?;
        let old_metadata = prefix[..prefix_len]
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case(b"chara\0"))
            || prefix[..prefix_len]
                .get(..5)
                .is_some_and(|p| p.eq_ignore_ascii_case(b"ccv3\0"));
        if kind == b"IEND" {
            write_text_chunk(output, b"chara", card)?;
            let mut v3 = card.clone();
            v3["spec"] = json!("chara_card_v3");
            v3["spec_version"] = json!("3.0");
            write_text_chunk(output, b"ccv3", &v3)?;
        }
        let remaining = u64::from(len) + 4 - prefix_len as u64;
        let mut tail = (&mut *input).take(remaining);
        let copied = if old_metadata {
            io::copy(&mut tail, &mut io::sink())?
        } else {
            output.write_all(&chunk)?;
            output.write_all(&prefix[..prefix_len])?;
            io::copy(&mut tail, output)?
        };
        if copied != remaining {
            return Err(invalid("Truncated PNG chunk"));
        }
        if kind == b"IEND" {
            return Ok(());
        }
    }
}

async fn edit(
    Profile(app): Profile,
    OriginalUri(uri): OriginalUri,
    request: Request,
) -> ApiResult<Response> {
    let (form, upload) = character_form(request, &app).await?;
    if form["ch_name"]
        .as_str()
        .is_none_or(|name| name.is_empty() || name == ".")
    {
        return Ok((
            StatusCode::BAD_REQUEST,
            axum::response::Html("Error: invalid name."),
        )
            .into_response());
    }
    let crop = crop_query(&uri);
    storage::blocking(move || {
        let avatar = storage::string(&form, "avatar_url")?;
        let file = storage::path(&app.user_data.profile, &["characters", avatar])?;
        let _lock = app.user_data.writes.blocking_lock();
        let mut card = card_from_form(&form, &app.user_data.profile, SystemTime::now());
        card["name"] = form["ch_name"].clone();
        card["data"]["name"] = form["ch_name"].clone();
        let fields = card.as_object_mut().unwrap();
        for key in ["chat", "create_date"] {
            if let Some(value) = form.get(key) {
                fields.insert(key.to_owned(), value.clone());
            } else {
                fields.shift_remove(key);
            }
        }
        if let Some(image) = upload {
            let image = image_with_card(&image, crop.as_ref(), &card)?;
            storage::atomic_write(&file, |writer| writer.write_all(&image))?;
        } else {
            replace_metadata(&file, &card)?;
        }
        Ok((StatusCode::OK, "OK").into_response())
    })
    .await
}

async fn edit_avatar(
    Profile(app): Profile,
    OriginalUri(uri): OriginalUri,
    request: Request,
) -> ApiResult<Response> {
    let (form, upload) = character_form(request, &app).await?;
    let Some(image) = upload else {
        return Ok((
            StatusCode::BAD_REQUEST,
            axum::response::Html("Error: no file uploaded"),
        )
            .into_response());
    };
    let Some(avatar) = form["avatar_url"].as_str().filter(|name| !name.is_empty()) else {
        return Ok((
            StatusCode::BAD_REQUEST,
            axum::response::Html("Error: no avatar_url in request body"),
        )
            .into_response());
    };
    let avatar = avatar.to_owned();
    let crop = crop_query(&uri);
    storage::blocking(move || {
        let path = storage::path(&app.user_data.profile, &["characters", &avatar])?;
        let _lock = app.user_data.writes.blocking_lock();
        if !path.is_file() {
            return Ok((
                StatusCode::BAD_REQUEST,
                axum::response::Html("Error: character file does not exist"),
            )
                .into_response());
        }
        let card = serde_json::from_str::<Value>(&metadata(&path)?).map_err(ApiError::internal)?;
        let image = image_with_card(&image, crop.as_ref(), &card)?;
        storage::atomic_write(&path, |writer| writer.write_all(&image))?;
        Ok((StatusCode::OK, "OK").into_response())
    })
    .await
}

async fn edit_attribute(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Response> {
    storage::blocking(move || {
        let avatar = storage::string(&body, "avatar_url")?;
        let name = storage::string(&body, "ch_name")?;
        let field = storage::string(&body, "field")?;
        if name == "." || field == "json_data" {
            return Err(ApiError::bad("Invalid character field"));
        }
        let path = storage::path(&app.user_data.profile, &["characters", avatar])?;
        let _lock = app.user_data.writes.blocking_lock();
        let mut card =
            serde_json::from_str::<Value>(&metadata(&path)?).map_err(ApiError::internal)?;
        if card.get(field).is_none() && card["data"].get(field).is_none() {
            return Err(ApiError::bad("Invalid field"));
        }
        card[field] = body["value"].clone();
        card["data"][field] = body["value"].clone();
        replace_metadata(&path, &card).map_err(ApiError::internal)?;
        Ok((StatusCode::OK, "OK").into_response())
    })
    .await
}

fn card_path<'a>(card: &'a Value, path: &str) -> Option<&'a Value> {
    let mut value = card;
    let path = path.replace(['[', ']'], ".");
    for key in path.split('.').filter(|key| !key.is_empty()) {
        value = if value.is_array() {
            value.get(key.parse::<usize>().ok()?)?
        } else {
            value.get(key.trim_matches(['\'', '"']))?
        };
    }
    Some(value)
}

fn unset_field(card: &mut Value, path: &str) {
    let mut value = card;
    let path = path.replace(['[', ']'], ".");
    let mut keys = path.split('.').filter(|key| !key.is_empty()).peekable();
    while let Some(key) = keys.next() {
        let key = key.trim_matches(['\'', '"']);
        if keys.peek().is_none() {
            if let Some(fields) = value.as_object_mut() {
                fields.shift_remove(key);
            } else if let Ok(index) = key.parse::<usize>()
                && let Some(entry) = value.get_mut(index)
            {
                *entry = Value::Null;
            }
            return;
        }
        let next = if value.is_array() {
            key.parse::<usize>()
                .ok()
                .and_then(|index| value.get_mut(index))
        } else {
            value.get_mut(key)
        };
        let Some(next) = next else { return };
        value = next;
    }
}

fn remove_unset(card: &mut Value, update: &Value) {
    if let Some(fields) = update.as_object() {
        for (key, value) in fields {
            if value == "__@@UNSET@@__" {
                if let Some(fields) = card.as_object_mut()
                    && fields.shift_remove(key).is_some()
                {
                    continue;
                }
                unset_field(card, key);
            } else if value.is_object()
                && let Some(target) = card.get_mut(key)
            {
                remove_unset(target, value);
            }
        }
    }
}

fn validate_card_spec(card: &Value) -> Result<(), &'static str> {
    // A failed V2 validation is followed by V3 validation in the reference.
    if card["spec"] == "chara_card_v2"
        && card["spec_version"] == "2.0"
        && [
            "name",
            "description",
            "personality",
            "scenario",
            "first_mes",
            "mes_example",
            "creator_notes",
            "system_prompt",
            "post_history_instructions",
            "alternate_greetings",
            "tags",
            "creator",
            "character_version",
            "extensions",
        ]
        .iter()
        .all(|key| card["data"].get(key).is_some())
        && card["data"]["alternate_greetings"].is_array()
        && card["data"]["tags"].is_array()
        && js_object(&card["data"]["extensions"])
    {
        let book = &card["data"]["character_book"];
        if !storage::truthy(book)
            || (book.get("extensions").is_some()
                && js_object(&book["extensions"])
                && book["entries"].is_array())
        {
            return Ok(());
        }
    }
    if card["spec"] != "chara_card_v3" {
        return Err("spec");
    }
    if let Some(version) = card.get("spec_version") {
        let version = match version {
            Value::Null | Value::Bool(false) => 0.0,
            Value::Bool(true) => 1.0,
            value => {
                let text = storage::string_coercion(Some(value));
                let text = text.trim();
                if text.is_empty() {
                    0.0
                } else {
                    text.parse().unwrap_or(f64::NAN)
                }
            }
        };
        if !version.is_nan() && !(3.0..4.0).contains(&version) {
            return Err("spec_version");
        }
    }
    if !card["data"].is_object() && !card["data"].is_array() {
        return Err("No tavern card data found");
    }
    Ok(())
}

fn js_object(value: &Value) -> bool {
    value.is_object() || value.is_array() || value.is_null()
}

fn merge_character_file(
    app: &App,
    avatar: &str,
    update: &Value,
    filter: Option<&str>,
) -> Result<bool, String> {
    let path = storage::path(&app.user_data.profile, &["characters", avatar])
        .map_err(|error| error.1.to_owned())?;
    let _lock = app.user_data.writes.blocking_lock();
    let raw = metadata(&path).map_err(|error| error.to_string())?;
    let mut card: Value = serde_json::from_str(&raw).map_err(|error| error.to_string())?;
    if filter.is_some_and(|path| card.get(path).is_none() && card_path(&card, path).is_none()) {
        return Ok(false);
    }
    let Some(fields) = card.as_object_mut() else {
        return Err("Invalid character file".to_owned());
    };
    fields.shift_remove("json_data");
    let mut update = update.clone();
    if let Some(fields) = update.as_object_mut() {
        fields.shift_remove("json_data");
    }
    merge_json(&mut card, &update);
    remove_unset(&mut card, &update);
    let has_v1 = [
        "name",
        "description",
        "personality",
        "scenario",
        "first_mes",
        "mes_example",
    ]
    .iter()
    .all(|key| card.get(key).is_some());
    if !has_v1 {
        validate_card_spec(&card).map_err(str::to_owned)?;
    }
    replace_metadata(&path, &card).map_err(|error| error.to_string())?;
    Ok(true)
}

async fn merge_attributes(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Response> {
    storage::blocking(move || {
        if let Some(avatars) = body["avatars"].as_array() {
            let update = &body["data"];
            if !update.is_object() {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "message": "No valid update data provided." })),
                )
                    .into_response());
            }
            let names = if avatars.is_empty() {
                fs::read_dir(storage::path(&app.user_data.profile, &["characters"])?)?
                    .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                    .filter(|name| {
                        Path::new(name)
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
                    })
                    .collect::<Vec<_>>()
            } else {
                let mut names = Vec::with_capacity(avatars.len());
                for value in avatars {
                    let Some(name) = value.as_str().filter(|name| {
                        validate_character_filename(name).is_ok()
                            && Path::new(name)
                                .extension()
                                .and_then(|ext| ext.to_str())
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
                    }) else {
                        let name = storage::string_coercion(Some(value));
                        return Ok((
                            StatusCode::BAD_REQUEST,
                            Json(json!({
                                "message": format!("Invalid avatar filename: {name}")
                            })),
                        )
                            .into_response());
                    };
                    names.push(name.to_owned());
                }
                names
            };
            let filter = body["filter"]["path"].as_str();
            let (mut updated, mut skipped, mut failed) = (Vec::new(), Vec::new(), Vec::new());
            for avatar in names {
                match merge_character_file(&app, &avatar, update, filter) {
                    Ok(true) => updated.push(avatar),
                    Ok(false) => skipped.push(avatar),
                    Err(_) => failed.push(avatar),
                }
            }
            return Ok(
                Json(json!({ "updated": updated, "skipped": skipped, "failed": failed }))
                    .into_response(),
            );
        }
        let avatar = storage::string(&body, "avatar")?;
        match merge_character_file(&app, avatar, &body, None) {
            Ok(_) => Ok((StatusCode::OK, "OK").into_response()),
            Err(error) => Ok((
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "message": format!("Validation failed for {avatar}"),
                    "error": error,
                })),
            )
                .into_response()),
        }
    })
    .await
}

async fn duplicate(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Response> {
    let Some(avatar) = body["avatar_url"].as_str().filter(|name| !name.is_empty()) else {
        return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
    };
    if validate_character_filename(avatar).is_err() {
        return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
    }
    storage::blocking(move || {
        let avatar = storage::sanitize_filename(body["avatar_url"].as_str().unwrap_or_default());
        let source = storage::path(&app.user_data.profile, &["characters", &avatar])?;
        let _lock = app.user_data.writes.blocking_lock();
        let mut input = match File::open(&source) {
            Ok(input) => input,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok((StatusCode::NOT_FOUND, "Not Found").into_response());
            }
            Err(error) => return Err(error.into()),
        };
        let stem = source
            .file_stem()
            .and_then(|part| part.to_str())
            .unwrap_or(&avatar);
        let extension = &avatar[stem.len()..];
        let (stem, mut suffix) = stem
            .rsplit_once('_')
            .and_then(|(base, index)| {
                index
                    .parse::<i64>()
                    .ok()?
                    .checked_add(1)
                    .map(|next| (base, next))
            })
            .unwrap_or((stem, 1));
        loop {
            let name = format!("{stem}_{suffix}{extension}");
            let target = storage::path(&app.user_data.profile, &["characters", &name])?;
            if !target.exists() {
                storage::atomic_write(&target, |output| io::copy(&mut input, output).map(|_| ()))?;
                return Ok(Json(json!({ "path": name })).into_response());
            }
            suffix = suffix
                .checked_add(1)
                .ok_or_else(|| ApiError::internal("Character suffix overflow"))?;
        }
    })
    .await
}

async fn export(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Response> {
    let (Some(format), Some(avatar)) = (body["format"].as_str(), body["avatar_url"].as_str())
    else {
        return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
    };
    if format.is_empty() || validate_character_filename(avatar).is_err() || avatar.is_empty() {
        return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
    }
    storage::blocking(move || {
        let avatar = storage::sanitize_filename(body["avatar_url"].as_str().unwrap_or_default());
        let path = storage::path(&app.user_data.profile, &["characters", &avatar])?;
        if !path.is_file() {
            return Ok((StatusCode::NOT_FOUND, "Not Found").into_response());
        }
        let format = body["format"].as_str().unwrap_or_default();
        if !matches!(format, "json" | "png") {
            return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
        }
        let _lock = app.user_data.writes.blocking_lock();
        let card = metadata(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
        let Some(mut card) = card.filter(Value::is_object) else {
            return Ok(if format == "json" {
                (StatusCode::BAD_REQUEST, "Bad Request").into_response()
            } else {
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
            });
        };
        if format == "json" {
            project_card(&mut card);
        }
        if !card["data"].is_object() {
            card["data"] = json!({});
        }
        if !card["data"]["extensions"].is_object() {
            card["data"]["extensions"] = json!({});
        }
        card["fav"] = json!(false);
        card["data"]["extensions"]["fav"] = json!(false);
        card.as_object_mut().unwrap().shift_remove("chat");
        if format == "json" {
            let mut json = Vec::new();
            let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
            let mut serializer = serde_json::Serializer::with_formatter(&mut json, formatter);
            serde::Serialize::serialize(&card, &mut serializer).map_err(ApiError::internal)?;
            return Ok((
                [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
                json,
            )
                .into_response());
        }
        let mut output = Vec::new();
        write_card_png(&mut BufReader::new(File::open(&path)?), &mut output, &card)?;
        let disposition = format!("attachment; filename=\"{}\"", encode_uri(&avatar));
        let disposition = HeaderValue::from_str(&disposition).map_err(ApiError::internal)?;
        Ok((
            [
                (header::CONTENT_TYPE, HeaderValue::from_static("image/png")),
                (header::CONTENT_DISPOSITION, disposition),
            ],
            output,
        )
            .into_response())
    })
    .await
}

pub(crate) fn encode_uri(text: &str) -> String {
    let mut encoded = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b";,/?:@&=+$-_.!~*'()#".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            write!(&mut encoded, "%{byte:02X}").unwrap();
        }
    }
    encoded
}
