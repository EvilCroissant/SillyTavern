use std::collections::HashMap;

use base64::{Engine, engine::general_purpose::STANDARD};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Map, Value, json};

use crate::{App, catalog, model_http::FetchError, storage};

pub const PROCESSING_TYPES: &[&str] = &[
    "",
    "claude",
    "merge",
    "merge_tools",
    "semi",
    "semi_tools",
    "strict",
    "strict_tools",
    "single",
];

pub(super) struct Names {
    character: String,
    user: String,
    group: Vec<String>,
}

impl Names {
    pub(super) fn from_body(body: &Value) -> Self {
        let name = |key| {
            body.get(key)
                .filter(|value| storage::truthy(value))
                .map_or_else(String::new, |value| storage::string_coercion(Some(value)))
        };
        Self {
            character: name("char_name"),
            user: name("user_name"),
            group: body["group_names"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|name| storage::string_coercion(Some(name)))
                .collect(),
        }
    }

    fn character_prefix(&self, message: &str) -> bool {
        self.group.iter().any(|name| {
            message
                .strip_prefix(name)
                .is_some_and(|text| text.starts_with(": "))
        })
    }

    pub(super) fn prefix_example(
        &self,
        message: &mut Map<String, Value>,
    ) -> Result<(), FetchError> {
        let prefix = match message.get("name").and_then(Value::as_str) {
            Some("example_user") => &self.user,
            Some("example_assistant")
                if !message
                    .get("content")
                    .and_then(Value::as_str)
                    .is_some_and(|text| self.character_prefix(text)) =>
            {
                &self.character
            }
            _ => return Ok(()),
        };
        if !prefix.is_empty() {
            prefix_message(message, prefix)?;
        }
        Ok(())
    }

    pub(super) fn prefix_named_text(
        &self,
        name: &Value,
        part: &mut Value,
    ) -> Result<(), FetchError> {
        if !storage::truthy(name) {
            return Ok(());
        }
        let prefix = match name.as_str() {
            Some("example_user") if !self.user.is_empty() => self.user.clone(),
            Some("example_assistant") if should_add_character(&part["text"], self) => {
                self.character.clone()
            }
            Some("example_user" | "example_assistant") => return Ok(()),
            _ => storage::string_coercion(Some(name)),
        };
        let text = part.get_mut("text").ok_or_else(|| {
            FetchError::unknown("Cannot read properties of undefined (reading 'startsWith')")
        })?;
        if !text.is_string() {
            return Err(FetchError::unknown(if text.is_null() {
                "Cannot read properties of null (reading 'startsWith')"
            } else {
                "part.text.startsWith is not a function"
            }));
        }
        add_prefix(text, &prefix)
    }
}

#[derive(Clone, Copy)]
struct Mode {
    strict: bool,
    placeholders: bool,
    single: bool,
    tools: bool,
}

pub fn apply(app: &App, body: &mut Value, kind: &str) -> Result<(), FetchError> {
    if kind.is_empty() || !PROCESSING_TYPES.contains(&kind) {
        return Ok(());
    }
    let names = Names::from_body(body);
    let placeholder = catalog::config_json(
        &app.config,
        "promptPlaceholder",
        json!("Let's get started."),
    );
    let Some(Value::Array(messages)) = body.get_mut("messages").map(Value::take) else {
        return Ok(());
    };
    let mode = Mode {
        strict: !matches!(kind, "merge" | "claude" | "merge_tools"),
        placeholders: matches!(kind, "strict" | "strict_tools"),
        single: kind == "single",
        tools: kind.ends_with("_tools"),
    };
    body["messages"] = Value::Array(merge(messages, &names, &placeholder, mode)?);
    Ok(())
}

fn add_prefix(content: &mut Value, prefix: &str) -> Result<(), FetchError> {
    let text = content
        .as_str()
        .ok_or_else(|| FetchError::unknown("message.content.startsWith is not a function"))?;
    if !text
        .strip_prefix(prefix)
        .is_some_and(|suffix| suffix.starts_with(": "))
    {
        *content = json!(format!("{prefix}: {text}"));
    }
    Ok(())
}

fn should_add_character(content: &Value, names: &Names) -> bool {
    !names.character.is_empty()
        && !content
            .as_str()
            .is_some_and(|content| names.character_prefix(content))
}

pub(super) fn mistral(app: &App, body: &mut Value) -> Result<(), FetchError> {
    let names = Names::from_body(body);
    let Some(Value::Array(mut messages)) = body.get_mut("messages").map(Value::take) else {
        body["messages"] = json!([]);
        return Ok(());
    };
    if catalog::config_bool(&app.config, "mistral.enablePrefix", false)
        && let Some(last) = messages
            .last_mut()
            .filter(|message| message["role"] == "assistant")
    {
        last["prefix"] = json!(true);
    }
    for message in &mut messages {
        mistral_message(message, &names)?;
    }

    let mut result: Vec<Value> = Vec::with_capacity(messages.len());
    let mut last_user: Option<usize> = None;
    for message in messages {
        if message["role"] == "user" {
            if result.last().is_some_and(|last| last["role"] == "tool")
                && let Some(index) = last_user
            {
                let previous = &mut result[index]["content"];
                *previous = json!(format!(
                    "{}\n\n{}",
                    storage::string_coercion(Some(previous)),
                    storage::string_coercion(message.get("content"))
                ));
                continue;
            }
            if storage::truthy(&message["content"]) {
                last_user = Some(result.len());
            }
        }
        result.push(message);
    }
    for index in 1..result.len() {
        if result[index - 1]["role"] == "assistant" && result[index]["role"] == "system" {
            result[index]["role"] = json!("user");
        }
    }
    body["messages"] = Value::Array(result);
    Ok(())
}

fn mistral_message(message: &mut Value, names: &Names) -> Result<(), FetchError> {
    let Some(message) = message.as_object_mut() else {
        return Err(FetchError::unknown("Invalid prompt message"));
    };
    if let Some(Value::Array(calls)) = message.get_mut("tool_calls") {
        for call in calls {
            let id = mistral_tool_id(call.get("id"))?;
            call["id"] = json!(id);
        }
    }
    if message.get("role").is_some_and(|role| role == "tool")
        && let Some(id) = message.get_mut("tool_call_id")
    {
        *id = json!(mistral_tool_id(Some(id))?);
    }

    let is_system = message.get("role").is_some_and(|role| role == "system");
    let name = message.get("name").cloned().unwrap_or_default();
    if is_system {
        if matches!(name.as_str(), Some("example_assistant" | "example_user")) {
            names.prefix_example(message)?;
            message.shift_remove("name");
        }
    } else if storage::truthy(&name) {
        let prefix = storage::string_coercion(Some(&name));
        let content = message
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| FetchError::unknown("message.content.startsWith is not a function"))?;
        if !content
            .strip_prefix(&prefix)
            .is_some_and(|suffix| suffix.starts_with(": "))
        {
            prefix_message(message, &prefix)?;
            message.shift_remove("name");
        }
    }
    Ok(())
}

fn mistral_tool_id(id: Option<&Value>) -> Result<String, FetchError> {
    let id = id
        .and_then(Value::as_str)
        .ok_or_else(|| FetchError::unknown("Invalid Mistral tool call ID"))?;
    let digest = ring::digest::digest(&ring::digest::SHA512, id.as_bytes());
    const HEX: &[u8] = b"0123456789abcdef";
    Ok((0..9)
        .map(|index| {
            let byte = digest.as_ref()[index / 2];
            let nibble = if index % 2 == 0 {
                byte >> 4
            } else {
                byte & 0xf
            };
            char::from(HEX[nibble as usize])
        })
        .collect())
}

fn prefix_message(message: &mut Map<String, Value>, prefix: &str) -> Result<(), FetchError> {
    let content = message
        .get_mut("content")
        .ok_or_else(|| FetchError::unknown("Missing prompt content"))?;
    add_prefix(content, prefix)
}

pub(super) fn xai(body: &mut Value) -> Result<(), FetchError> {
    let names = Names::from_body(body);
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        body["messages"] = json!([]);
        return Ok(());
    };
    for message in messages {
        let Some(message) = message.as_object_mut() else {
            return Err(FetchError::unknown("Invalid prompt message"));
        };
        let name = message.get("name").cloned().unwrap_or_default();
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !storage::truthy(&name) || role == "user" {
            continue;
        }
        if (!names.character.is_empty() || !names.user.is_empty())
            && message.get("content").and_then(Value::as_str).is_none()
        {
            return Err(FetchError::unknown(
                "message.content.startsWith is not a function",
            ));
        }
        let prefix = if role == "system" && name == "example_user" {
            names.user.as_str()
        } else if (role == "assistant" || role == "system" && name == "example_assistant")
            && message
                .get("content")
                .is_some_and(|content| should_add_character(content, &names))
        {
            names.character.as_str()
        } else {
            ""
        };
        if !prefix.is_empty() {
            prefix_message(message, prefix)?;
        }
        message.shift_remove("name");
    }
    Ok(())
}

fn merge(
    messages: Vec<Value>,
    names: &Names,
    placeholder: &Value,
    mode: Mode,
) -> Result<Vec<Value>, FetchError> {
    let mut merged: Vec<Map<String, Value>> = Vec::with_capacity(messages.len().max(1));
    let mut tokens = HashMap::new();
    let rng = SystemRandom::new();
    for message in messages {
        let Value::Object(mut message) = message else {
            return Err(FetchError::unknown("Invalid prompt message"));
        };
        let mut content = message.shift_remove("content").unwrap_or(Value::Null);
        if !storage::truthy(&content) {
            content = json!("");
        }
        if let Value::Array(parts) = content {
            let mut flattened = Vec::with_capacity(parts.len());
            for part in parts {
                let text = match part["type"].as_str() {
                    Some("text") => part
                        .get("text")
                        .filter(|text| !text.is_null())
                        .map_or_else(String::new, |text| storage::string_coercion(Some(text))),
                    Some("image_url" | "video_url" | "audio_url") => {
                        let mut bytes = [0; 32];
                        rng.fill(&mut bytes).map_err(|_| {
                            FetchError::unknown("Could not allocate prompt media token")
                        })?;
                        let key = STANDARD.encode(bytes);
                        tokens.insert(key.clone(), part);
                        key
                    }
                    _ if part.is_null() => {
                        return Err(FetchError::unknown(
                            "Cannot read properties of null (reading 'type')",
                        ));
                    }
                    _ => String::new(),
                };
                flattened.push(text);
            }
            content = json!(flattened.join("\n\n"));
        }
        let name = message.shift_remove("name").unwrap_or(Value::Null);
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if role == "system" {
            if name == "example_assistant" && should_add_character(&content, names) {
                add_prefix(&mut content, &names.character)?;
            }
            if name == "example_user" && !names.user.is_empty() {
                add_prefix(&mut content, &names.user)?;
            }
        } else if storage::truthy(&name) {
            add_prefix(&mut content, &storage::string_coercion(Some(&name)))?;
        }
        let user_role = role == "user" || (role == "tool" && !mode.tools);
        if mode.single {
            if role == "assistant" && should_add_character(&content, names) {
                add_prefix(&mut content, &names.character)?;
            } else if user_role && !names.user.is_empty() {
                add_prefix(&mut content, &names.user)?;
            }
            message.insert("role".into(), json!("user"));
        } else if role == "tool" && !mode.tools {
            message.insert("role".into(), json!("user"));
        }
        if !mode.tools {
            message.shift_remove("tool_calls");
            message.shift_remove("tool_call_id");
        }
        let role = message.get("role");
        if storage::truthy(&content)
            && role.is_none_or(|role| role != "tool")
            && let Some(last) = merged.last_mut().filter(|last| last.get("role") == role)
            && let Some(last_content) = last.get_mut("content")
        {
            if !last_content.is_string() {
                *last_content = json!(storage::string_coercion(Some(last_content)));
            }
            if let Value::String(last_content) = last_content {
                last_content.push_str("\n\n");
                last_content.push_str(&storage::string_coercion(Some(&content)));
            }
        } else {
            message.insert("content".into(), content);
            merged.push(message);
        }
    }
    if merged.is_empty() {
        merged.push(placeholder_message(placeholder));
    }
    if !tokens.is_empty() {
        for message in &mut merged {
            let Some(content) = message.get_mut("content") else {
                continue;
            };
            let text = content
                .as_str()
                .ok_or_else(|| FetchError::unknown("message.content.includes is not a function"))?;
            if tokens.keys().any(|token| text.contains(token)) {
                let mut parts: Vec<Value> = Vec::new();
                for segment in text.split("\n\n") {
                    if let Some(media) = tokens.get(segment) {
                        parts.push(media.clone());
                    } else if let Some(last) =
                        parts.last_mut().filter(|part| part["type"] == "text")
                    {
                        if let Some(Value::String(text)) = last.get_mut("text") {
                            text.push_str("\n\n");
                            text.push_str(segment);
                        }
                    } else {
                        parts.push(json!({"type": "text", "text": segment}));
                    }
                }
                *content = Value::Array(parts);
            }
        }
    }
    if mode.strict {
        for message in merged.iter_mut().skip(1) {
            if message.get("role").is_some_and(|role| role == "system") {
                message.insert("role".into(), json!("user"));
            }
        }
        if mode.placeholders {
            match merged[0].get("role").and_then(Value::as_str) {
                Some("system")
                    if !merged
                        .get(1)
                        .and_then(|next| next.get("role"))
                        .is_some_and(|role| role == "user") =>
                {
                    merged.insert(1, placeholder_message(placeholder));
                }
                Some("system" | "user") => {}
                _ => merged.insert(0, placeholder_message(placeholder)),
            }
        }
        return merge(
            merged.into_iter().map(Value::Object).collect(),
            names,
            placeholder,
            Mode {
                strict: false,
                single: false,
                ..mode
            },
        );
    }
    Ok(merged.into_iter().map(Value::Object).collect())
}

fn placeholder_message(placeholder: &Value) -> Map<String, Value> {
    Map::from_iter([
        ("role".into(), json!("user")),
        ("content".into(), placeholder.clone()),
    ])
}

pub fn as_text(messages: &Value) -> Result<String, FetchError> {
    if let Some(text) = messages.as_str() {
        return Ok(text.to_owned());
    }
    let messages = messages.as_array().ok_or_else(|| {
        FetchError::unknown(if messages.is_null() {
            "Cannot read properties of undefined (reading 'forEach')"
        } else {
            "messages.forEach is not a function"
        })
    })?;
    let mut lines = Vec::with_capacity(messages.len());
    for message in messages {
        let prefix = if message["role"] == "system" {
            message.get("name").map_or_else(
                || "System".into(),
                |name| storage::string_coercion(Some(name)),
            )
        } else {
            storage::string_coercion(message.get("role"))
        };
        lines.push(format!(
            "{prefix}: {}",
            storage::string_coercion(message.get("content"))
        ));
    }
    Ok(lines.join("\n") + "\nassistant:")
}

pub fn embed_audio(messages: &mut Value) {
    let Some(messages) = messages.as_array_mut() else {
        return;
    };
    for parts in messages
        .iter_mut()
        .filter_map(|message| message.get_mut("content")?.as_array_mut())
    {
        for part in parts {
            if part["type"] != "audio_url" {
                continue;
            }
            let Some(data) = part["audio_url"]["url"]
                .as_str()
                .and_then(|url| url.strip_prefix("data:"))
            else {
                continue;
            };
            let mut pieces = data.split(',');
            let mime = pieces
                .next()
                .unwrap_or_default()
                .split(';')
                .next()
                .unwrap_or_default();
            let mut input = json!({"format": if mime == "audio/wav" { "wav" } else { "mp3" }});
            if let Some(data) = pieces.next() {
                input["data"] = json!(data);
            }
            part["type"] = json!("input_audio");
            part["input_audio"] = input;
            if let Some(part) = part.as_object_mut() {
                part.shift_remove("audio_url");
            }
        }
    }
}

pub fn flatten_schema(schema: &mut Value) -> Result<(), FetchError> {
    flatten_schema_for(schema, false)
}

pub(super) fn flatten_google_schema(schema: &mut Value) -> Result<(), FetchError> {
    flatten_schema_for(schema, true)
}

fn flatten_schema_for(schema: &mut Value, google: bool) -> Result<(), FetchError> {
    let Some(value) = schema
        .get_mut("value")
        .filter(|value| storage::truthy(value))
    else {
        return Ok(());
    };
    let defs = value
        .as_object_mut()
        .and_then(|object| object.shift_remove("$defs"))
        .unwrap_or(Value::Null);
    *value = expand(value.take(), &defs, &mut Vec::new(), google)?;
    if let Some(fields) = value.as_object_mut() {
        fields.shift_remove("$schema");
    }
    Ok(())
}

fn expand(
    value: Value,
    definitions: &Value,
    parents: &mut Vec<String>,
    google: bool,
) -> Result<Value, FetchError> {
    match value {
        Value::Object(mut object) => {
            if let Some(reference) = object.get("$ref").filter(|reference| !reference.is_null()) {
                let reference = reference
                    .as_str()
                    .ok_or_else(|| FetchError::unknown("obj.$ref?.startsWith is not a function"))?;
                if reference.starts_with("#/$defs/") {
                    let name = reference.rsplit('/').next().unwrap_or_default().to_owned();
                    if parents.contains(&name) || !storage::truthy(&definitions[name.as_str()]) {
                        return Ok(json!({}));
                    }
                    let definition = definitions[name.as_str()].clone();
                    parents.push(name);
                    let result = expand(definition, definitions, parents, google);
                    parents.pop();
                    return result;
                }
            }
            if google {
                object.retain(|key, _| {
                    !matches!(
                        key.as_str(),
                        "default" | "additionalProperties" | "exclusiveMinimum" | "propertyNames"
                    )
                });
            }
            for value in object.values_mut() {
                *value = expand(value.take(), definitions, parents, google)?;
            }
            Ok(Value::Object(object))
        }
        Value::Array(values) => values
            .into_iter()
            .map(|value| expand(value, definitions, parents, google))
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        _ => Ok(value),
    }
}

pub(super) fn named_messages(
    app: &App,
    body: &mut Value,
    cohere: bool,
) -> Result<Vec<Value>, FetchError> {
    let names = Names::from_body(body);
    let Some(Value::Array(mut messages)) = body.get_mut("messages").map(Value::take) else {
        return if cohere {
            Err(FetchError::unknown("Expected messages"))
        } else {
            Ok(Vec::new())
        };
    };
    let mut system = Vec::new();
    if !cohere {
        let count = messages
            .iter()
            .take_while(|message| message["role"] == "system")
            .count();
        for mut message in messages.drain(..count) {
            if let Some(map) = message.as_object_mut() {
                names.prefix_example(map)?;
            }
            system.push(storage::string_coercion(message.get("content")));
        }
    }
    if messages.is_empty() {
        let placeholder = catalog::config_json(
            &app.config,
            "promptPlaceholder",
            json!("Let's get started."),
        );
        messages.push(json!({"role":"user","content":placeholder}));
    }
    let mut output: Vec<Value> = Vec::with_capacity(messages.len() + 1);
    if !system.is_empty() {
        output.push(json!({"role":"system","content":system.join("\n\n").trim()}));
    }
    for mut message in messages {
        if cohere && let Some(calls) = message["tool_calls"].as_array() {
            message["content"] = if output
                .last()
                .is_some_and(|previous| previous["role"] == "assistant")
            {
                output.pop().unwrap()["content"].take()
            } else {
                let functions = calls
                    .iter()
                    .map(|call| call["function"]["name"].as_str().unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join(", ");
                json!(format!("I'm going to call a tool for that: {functions}"))
            };
        }
        if let Some(map) = message.as_object_mut()
            && let Some(name) = map.get("name").cloned()
        {
            if map.get("role").is_some_and(|role| role == "system") {
                if cohere {
                    names.prefix_example(map)?;
                }
            } else {
                prefix_message(map, &storage::string_coercion(Some(&name)))?;
            }
            map.shift_remove("name");
        }
        if !cohere
            && let Some(previous) = output
                .last_mut()
                .filter(|prev| prev["role"] == message["role"])
        {
            previous["content"] = json!(format!(
                "{}\n\n{}",
                storage::string_coercion(previous.get("content")),
                storage::string_coercion(message.get("content"))
            ));
        } else {
            output.push(message);
        }
    }
    Ok(output)
}
