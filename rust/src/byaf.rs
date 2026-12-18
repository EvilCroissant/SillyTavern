use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::LazyLock,
    time::{Duration, SystemTime},
};

use regex::Regex;
use serde_json::{Value, json};

use crate::{ApiError, ApiResult, card_archive::CardArchive, characters, storage};

pub struct Byaf<'a> {
    archive: CardArchive<'a>,
    character: Value,
    character_path: String,
    scenarios: Vec<Value>,
}

impl<'a> Byaf<'a> {
    pub fn open(bytes: &'a [u8]) -> ApiResult<(Value, Self)> {
        let mut archive = CardArchive::open(bytes, false)?;
        let manifest = archive.json("manifest.json")?;
        let character_path = manifest["characters"][0]
            .as_str()
            .ok_or_else(|| ApiError::bad("Missing BYAF character path"))?
            .to_owned();
        let character = archive.json(&character_path)?;
        let mut scenarios: Vec<_> = manifest["scenarios"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|path| archive.json(path.as_str()?).ok())
            .collect();
        if scenarios.is_empty() {
            scenarios.push(json!({}));
        }
        let card = character_card(&manifest, &character, &scenarios);
        Ok((
            card,
            Self {
                archive,
                character,
                character_path,
                scenarios,
            },
        ))
    }

    pub fn filename(&self, card: &Value) -> String {
        let name = self.character["displayName"]
            .as_str()
            .filter(|name| !name.is_empty())
            .or_else(|| card["name"].as_str())
            .unwrap_or_default();
        storage::sanitize_filename_with(name, "_")
    }

    pub fn avatar_and_assets(
        &mut self,
        profile: &Path,
        filename: &str,
        card: &mut Value,
        user: Option<&Value>,
        replace: bool,
    ) -> ApiResult<Option<Vec<u8>>> {
        let mut avatar = None;
        let directory = self
            .character_path
            .rsplit_once('/')
            .map_or(".", |(directory, _)| directory);
        for icon in self.character["images"].as_array().into_iter().flatten() {
            let Some(path) = icon["path"].as_str() else {
                continue;
            };
            if replace && avatar.is_some() {
                break;
            }
            let Some(bytes) = self
                .archive
                .read(&format!("{directory}/{path}"))
                .ok()
                .flatten()
            else {
                continue;
            };
            if avatar.is_none() {
                avatar = Some(bytes);
            } else if let Some(name) = card["name"]
                .as_str()
                .map(storage::sanitize_filename)
                .filter(|name| !name.is_empty())
            {
                let folder = storage::path(profile, &["characters", &name])?;
                let label = storage::sanitize_filename_with(
                    icon["label"].as_str().unwrap_or_default(),
                    "_",
                );
                let label = if label.is_empty() { "alt" } else { &label };
                let Some(extension) = image_extension(path) else {
                    continue;
                };
                let target = numbered_file(&folder, label, &extension)?;
                storage::atomic_write(&target, |output| output.write_all(&bytes))?;
            }
        }
        if replace {
            return Ok(avatar);
        }

        let folder = storage::path(profile, &["user", "images", filename])?;
        let mut backgrounds: Vec<(Vec<String>, String, String)> = Vec::new();
        for scenario in &self.scenarios {
            let Some(path) = scenario["backgroundImage"]
                .as_str()
                .filter(|path| !path.is_empty())
            else {
                continue;
            };
            if backgrounds
                .iter()
                .any(|entry| entry.0.iter().any(|saved| saved == path))
            {
                continue;
            }
            let Some(bytes) = self.archive.read(path).ok().flatten() else {
                continue;
            };
            let hash = storage::sha256_hex(&bytes);
            if let Some(entry) = backgrounds.iter_mut().find(|entry| entry.1 == hash) {
                entry.0.push(path.to_owned());
                continue;
            }
            let Some(extension) = image_extension(path) else {
                continue;
            };
            let target = numbered_file(&folder, &format!("{filename}_bg"), &extension)?;
            storage::atomic_write(&target, |output| output.write_all(&bytes))?;
            let asset = target.file_name().and_then(|name| name.to_str()).unwrap();
            backgrounds.push((
                vec![path.to_owned()],
                hash,
                format!("/user/images/{filename}/{asset}"),
            ));
        }

        let name = card["name"].as_str().unwrap_or_default();
        let mut first_chat = None;
        let chat_folder = storage::path(profile, &["chats", filename])?;
        let now = SystemTime::now();
        for (index, scenario) in self.scenarios.iter().enumerate() {
            let background = scenario["backgroundImage"]
                .as_str()
                .and_then(|path| {
                    backgrounds
                        .iter()
                        .find(|entry| entry.0.iter().any(|saved| saved == path))
                })
                .map_or("", |entry| entry.2.as_str());
            let title = scenario["title"]
                .as_str()
                .filter(|title| !title.is_empty())
                .unwrap_or(name);
            let chat = scenario_chat(scenario, user, name, background, now)?;
            let mut time = now + Duration::from_millis(index as u64);
            let (stem, target) = loop {
                let date = storage::humanized_date_time(time);
                let stamp = format!(" - {date} imported");
                let mut title = storage::sanitize_filename_with(title, "_");
                let max_title = 255 - stamp.len() - ".jsonl".len();
                if title.len() > max_title {
                    title.truncate(title.floor_char_boundary(max_title));
                }
                let stem = format!("{title}{stamp}");
                let target = storage::path(&chat_folder, &[&format!("{stem}.jsonl")])?;
                if !target.exists() {
                    break (stem, target);
                }
                time += Duration::from_millis(1);
            };
            storage::atomic_write(&target, |output| {
                for (index, row) in chat.iter().enumerate() {
                    if index > 0 {
                        output.write_all(b"\n")?;
                    }
                    serde_json::to_writer(&mut *output, row)?;
                }
                Ok(())
            })?;
            first_chat.get_or_insert(stem);
        }
        if let Some(chat) = first_chat {
            card["chat"] = json!(chat);
        }
        Ok(avatar)
    }
}

fn image_extension(path: &str) -> Option<String> {
    let extension = Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("png")
        .to_ascii_lowercase();
    matches!(
        extension.as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "apng" | "avif" | "bmp" | "jfif"
    )
    .then_some(extension)
}

fn numbered_file(directory: &Path, base: &str, extension: &str) -> ApiResult<PathBuf> {
    for number in 1..=1000 {
        let filename = format!("{base} ({number}).{extension}");
        let target = storage::path(directory, &[&filename])?;
        if !target.exists() {
            return Ok(target);
        }
    }
    Err(ApiError::bad("No available BYAF asset filename"))
}

fn defaulted(value: &Value, default: Value) -> Value {
    if value.is_null() {
        default
    } else {
        value.clone()
    }
}

fn macros(value: &Value) -> String {
    static SPEAKER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)#\{(user|character)\}:").unwrap());
    static INLINE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\{(user|character)\}").unwrap());
    let value = if storage::truthy(value) {
        storage::string_coercion(Some(value))
    } else {
        String::new()
    };
    let speaker = SPEAKER.replace_all(&value, |caps: &regex::Captures| {
        if caps[1].eq_ignore_ascii_case("user") {
            "{{user}}:"
        } else {
            "{{char}}:"
        }
    });
    INLINE
        .replace_all(&speaker, |caps: &regex::Captures| {
            if speaker.as_bytes().get(caps.get(0).unwrap().end()) == Some(&b'}') {
                caps[0].to_owned()
            } else if caps[1].eq_ignore_ascii_case("user") {
                "{{user}}".to_owned()
            } else {
                "{{char}}".to_owned()
            }
        })
        .into_owned()
}

fn examples(scenario: &Value) -> String {
    let mut text = String::new();
    for example in scenario["exampleMessages"].as_array().into_iter().flatten() {
        if storage::truthy(&example["text"]) {
            text.push_str("<START>\n");
            text.push_str(&macros(&example["text"]));
            text.push('\n');
        }
    }
    text.truncate(text.trim_end().len());
    text
}

fn character_card(manifest: &Value, character: &Value, scenarios: &[Value]) -> Value {
    let scenario = &scenarios[0];
    let first = &scenario["firstMessages"][0]["text"];
    let mut alternate = Vec::new();
    for scenario in &scenarios[1..] {
        let text = &scenario["firstMessages"][0]["text"];
        if storage::truthy(text) && text != first {
            let greeting = macros(text);
            if !alternate.contains(&greeting) {
                alternate.push(greeting);
            }
        }
    }
    let name = if storage::truthy(&character["name"]) {
        character["name"].clone()
    } else {
        defaulted(&character["displayName"], json!(""))
    };
    let mut card = json!({
        "spec": "chara_card_v2",
        "spec_version": "2.0",
        "data": {
            "name": name,
            "description": macros(&character["persona"]),
            "personality": "",
            "scenario": macros(&scenario["narrative"]),
            "first_mes": macros(first),
            "mes_example": examples(scenario),
            "creator_notes": defaulted(&manifest["author"]["backyardURL"], json!("")),
            "system_prompt": macros(&scenario["formattingInstructions"]),
            "post_history_instructions": "",
            "alternate_greetings": alternate,
            "tags": if storage::truthy(&character["isNSFW"]) { json!(["nsfw"]) } else { json!([]) },
            "creator": defaulted(&manifest["author"]["name"], json!("")),
            "character_version": "",
            "extensions": {}
        }
    });
    if storage::truthy(&character["displayName"]) {
        card["data"]["extensions"]["display_name"] = character["displayName"].clone();
    }
    if let Some(items) = character["loreItems"]
        .as_array()
        .filter(|items| !items.is_empty())
    {
        let entries = items.iter().enumerate().filter(|(_, item)| storage::truthy(item))
            .map(|(index, item)| json!({
                "keys": macros(&item["key"]).split(',').map(str::trim).filter(|key| !key.is_empty()).collect::<Vec<_>>(),
                "content": macros(&item["value"]), "extensions": {}, "enabled": true, "insertion_order": index,
            })).collect::<Vec<_>>();
        card["data"]["character_book"] = json!({ "entries": entries, "extensions": {} });
    }
    card
}

fn scenario_chat(
    scenario: &Value,
    user: Option<&Value>,
    character: &str,
    background: &str,
    now: SystemTime,
) -> ApiResult<Vec<Value>> {
    let mut chat = vec![json!({
        "user_name": "unused", "character_name": "unused",
        "chat_metadata": {
            "scenario": defaulted(&scenario["narrative"], json!("")),
            "mes_example": examples(scenario),
            "system_prompt": macros(&scenario["formattingInstructions"]),
            "mes_examples_optional": defaulted(&scenario["canDeleteExampleMessages"], json!(false)),
            "byaf_model_settings": {
                "model": defaulted(&scenario["model"], json!("")),
                "temperature": defaulted(&scenario["temperature"], json!(1.2)),
                "top_k": defaulted(&scenario["topK"], json!(40)),
                "top_p": defaulted(&scenario["topP"], json!(0.9)),
                "min_p": defaulted(&scenario["minP"], json!(0.1)),
                "min_p_enabled": defaulted(&scenario["minPEnabled"], json!(true)),
                "repeat_penalty": defaulted(&scenario["repeatPenalty"], json!(1.05)),
                "repeat_penalty_tokens": defaulted(&scenario["repeatLastN"], json!(256)),
                "by_prompt_template": defaulted(&scenario["promptTemplate"], json!("general")),
                "grammar": scenario["grammar"]
            },
            "chat_backgrounds": if background.is_empty() { json!([]) } else { json!([background]) },
            "custom_background": if background.is_empty() { String::new() } else { format!("url(\"{}\")", characters::encode_uri(background)) }
        }
    })];
    let messages = scenario["messages"].as_array();
    let date = match messages {
        Some(messages) if messages.is_empty() => json!(storage::iso_date(now)),
        Some(messages) => messages
            .iter()
            .find_map(|message| message.get("createdAt"))
            .cloned()
            .ok_or_else(|| ApiError::bad("Missing BYAF chat timestamp"))?,
        None => Value::Null,
    };
    let greeting = &scenario["firstMessages"][0]["text"];
    if storage::truthy(greeting) {
        let mut message = json!({ "name": character, "is_user": false, "mes": greeting });
        if messages.is_some() {
            message["send_date"] = date;
        }
        chat.push(message);
    }
    if let Some(messages) = messages {
        let humans: Vec<_> = messages
            .iter()
            .filter(|message| message["type"] == "human")
            .collect();
        let ai: Vec<_> = messages
            .iter()
            .filter(|message| message["type"] == "ai")
            .collect();
        if humans.len() == ai.len() {
            for (human, ai) in humans.into_iter().zip(ai) {
                chat.push(chat_message(human, user, character)?);
                chat.push(chat_message(ai, user, character)?);
            }
        } else {
            for message in messages {
                chat.push(chat_message(message, user, character)?);
            }
        }
    }
    Ok(chat)
}

fn numeric_date(value: Option<&Value>) -> Value {
    match value {
        Some(Value::Null | Value::Bool(false)) => json!(0),
        Some(Value::Bool(true)) => json!(1),
        Some(Value::Number(number)) => json!(number),
        Some(value) => {
            let text = storage::string_coercion(Some(value));
            if text.trim().is_empty() {
                json!(0)
            } else {
                json!(text.trim().parse::<f64>().ok())
            }
        }
        None => Value::Null,
    }
}

fn active_timestamp(value: Option<&Value>) -> Option<i64> {
    if let Some(Value::String(text)) = value {
        return chrono::DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|date| date.timestamp_millis());
    }
    numeric_date(value).as_f64().map(|number| number as i64)
}

fn chat_message(message: &Value, user: Option<&Value>, character: &str) -> ApiResult<Value> {
    let human = message["type"] == "human";
    let mut result = json!({ "is_user": human });
    if human {
        if let Some(user) = user {
            result["name"] = user.clone();
        }
        result["send_date"] = numeric_date(message.get("createdAt"));
        if let Some(text) = message.get("text") {
            result["mes"] = text.clone();
        }
        return Ok(result);
    }
    let outputs = message["outputs"]
        .as_array()
        .filter(|outputs| !outputs.is_empty())
        .ok_or_else(|| ApiError::bad("Missing BYAF chat outputs"))?;
    let newest = outputs
        .iter()
        .reduce(|latest, next| {
            match (
                active_timestamp(latest.get("activeTimestamp")),
                active_timestamp(next.get("activeTimestamp")),
            ) {
                (Some(a), Some(b)) if a >= b => latest,
                _ => next,
            }
        })
        .unwrap();
    result["name"] = json!(character);
    result["send_date"] = numeric_date(newest.get("createdAt"));
    if let Some(text) = newest.get("text") {
        result["mes"] = text.clone();
    }
    result["swipes"] = json!(
        outputs
            .iter()
            .map(|output| &output["text"])
            .collect::<Vec<_>>()
    );
    result["swipe_id"] = json!(
        outputs
            .iter()
            .position(|output| output.get("text") == newest.get("text"))
            .map_or(-1, |index| index as i64)
    );
    Ok(result)
}
