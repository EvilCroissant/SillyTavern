use serde_json::{Map, Value, json};

use crate::{AppState, catalog, model_http::FetchError, storage};

use super::super::{copy, copy_as, prompt::Names};

pub(super) struct Messages {
    pub(super) system: Vec<Value>,
    pub(super) history: Vec<Value>,
}

pub(super) fn convert(
    app: &AppState,
    body: &mut Value,
    system_prompt: bool,
    use_tools: bool,
) -> Result<Messages, FetchError> {
    let names = Names::from_body(body);
    let Some(Value::Array(messages)) = body.get_mut("messages").map(Value::take) else {
        return Err(FetchError::unknown("Invalid Claude messages"));
    };
    let mut messages = messages.into_iter().peekable();
    let mut system = Vec::new();
    if system_prompt {
        while messages
            .peek()
            .is_some_and(|message| message["role"] == "system")
        {
            let Some(Value::Object(mut message)) = messages.next() else {
                return Err(FetchError::unknown("Invalid system message"));
            };
            names.prefix_example(&mut message)?;
            system.push(text_block(message.shift_remove("content")));
        }
        if messages.peek().is_none() {
            let text = catalog::config_json(
                &app.config,
                "promptPlaceholder",
                json!("Let's get started."),
            );
            let message = convert_message(json!({"role": "user", "content": text}), &names)?;
            return Ok(Messages {
                system,
                history: finish(vec![message], body, use_tools)?,
            });
        }
    }
    let history = messages
        .map(|message| convert_message(message, &names))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Messages {
        system,
        history: finish(history, body, use_tools)?,
    })
}

fn finish(
    mut history: Vec<Value>,
    body: &Value,
    use_tools: bool,
) -> Result<Vec<Value>, FetchError> {
    history = move_images(history)?;
    if storage::truthy(&body["assistant_prefill"]) {
        let text = body["assistant_prefill"]
            .as_str()
            .ok_or_else(|| FetchError::unknown("Invalid Claude prefill"))?;
        let text = text.trim_end_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}');
        history.push(json!({"role": "assistant", "content": [{"type": "text", "text": text}]}));
    }
    let mut merged: Vec<Value> = Vec::with_capacity(history.len());
    for mut message in history {
        if let Some(previous) = merged
            .last_mut()
            .filter(|item| item.get("role") == message.get("role"))
        {
            let content = message.get_mut("content").map(Value::take);
            let content = iterable_content(content)
                .ok_or_else(|| FetchError::unknown("Invalid Claude content"))?;
            blocks_mut(previous)?.extend(content);
        } else {
            merged.push(message);
        }
    }
    if !use_tools {
        for message in &mut merged {
            for block in blocks_mut(message)? {
                let typ = block["type"].as_str().unwrap_or_default();
                let tool_use = typ == "tool_use";
                let text = match typ {
                    "tool_use" => block.get("input").map(|input| json!(input.to_string())),
                    "tool_result" => block.get_mut("content").map(Value::take),
                    _ if block.is_null() => {
                        return Err(FetchError::unknown("Invalid Claude content block"));
                    }
                    _ => continue,
                };
                let fields = block
                    .as_object_mut()
                    .ok_or_else(|| FetchError::unknown("Invalid Claude content block"))?;
                fields.insert("type".into(), json!("text"));
                if let Some(text) = text {
                    fields.insert("text".into(), text);
                } else {
                    fields.shift_remove("text");
                }
                if tool_use {
                    for key in ["id", "name", "input"] {
                        fields.shift_remove(key);
                    }
                } else {
                    fields.shift_remove("tool_use_id");
                    fields.shift_remove("content");
                }
            }
        }
    }
    Ok(merged)
}

fn convert_message(message: Value, names: &Names) -> Result<Value, FetchError> {
    let Value::Object(mut message) = message else {
        return Err(FetchError::unknown("Invalid Claude message"));
    };
    match message.get("role").and_then(Value::as_str) {
        Some("assistant") if message.get("tool_calls").is_some_and(storage::truthy) => {
            let calls = message["tool_calls"]
                .as_array()
                .ok_or_else(|| FetchError::unknown("Invalid Claude tool calls"))?;
            let blocks = calls.iter().map(tool_use).collect::<Result<Vec<_>, _>>()?;
            message.insert("content".into(), Value::Array(blocks));
        }
        Some("tool") => {
            let mut block = Map::new();
            block.insert("type".into(), json!("tool_result"));
            if let Some(id) = message.shift_remove("tool_call_id") {
                block.insert("tool_use_id".into(), id);
            }
            if let Some(content) = message.shift_remove("content") {
                block.insert("content".into(), content);
            }
            message.insert("role".into(), json!("user"));
            message.insert("content".into(), json!([block]));
        }
        Some("system") => {
            names.prefix_example(&mut message)?;
            message.insert("role".into(), json!("user"));
            message.shift_remove("name");
        }
        _ => {}
    }
    let name = message.shift_remove("name").filter(storage::truthy);
    if let Some(content) = message.get_mut("content") {
        match content {
            Value::String(text) => {
                let text = with_name(name.as_ref(), Some(json!(text)));
                *content = json!([text_block(Some(text))]);
            }
            Value::Array(parts) => {
                for part in parts {
                    match part["type"].as_str() {
                        Some("image_url") => *part = image(part.pointer("/image_url/url"))?,
                        Some("text") => {
                            let text = part.get_mut("text").map(Value::take);
                            let text = if name.is_some() {
                                Some(with_name(name.as_ref(), text))
                            } else {
                                text
                            };
                            *part = text_block(Some(
                                text.filter(storage::truthy)
                                    .unwrap_or_else(|| json!("\u{200b}")),
                            ));
                        }
                        _ if part.is_null() => {
                            return Err(FetchError::unknown("Invalid Claude content block"));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    message.shift_remove("tool_calls");
    message.shift_remove("tool_call_id");
    Ok(Value::Object(message))
}

fn with_name(name: Option<&Value>, text: Option<Value>) -> Value {
    if let Some(name) = name {
        json!(format!(
            "{}: {}",
            storage::string_coercion(Some(name)),
            storage::string_coercion(text.as_ref())
        ))
    } else {
        text.unwrap_or_default()
    }
}

fn text_block(text: Option<Value>) -> Value {
    let mut block = json!({"type": "text"});
    if let Some(text) = text {
        block["text"] = text;
    }
    block
}

fn tool_use(call: &Value) -> Result<Value, FetchError> {
    let function = call
        .get("function")
        .filter(|value| !value.is_null())
        .ok_or_else(|| FetchError::unknown("Invalid Claude tool call"))?;
    let mut block = Map::new();
    block.insert("type".into(), json!("tool_use"));
    copy(&mut block, call, "id");
    copy(&mut block, function, "name");
    if let Some(input) = function.get("arguments") {
        let value = if let Some(text) = input.as_str() {
            serde_json::from_str(text).map_err(|error| FetchError::unknown(error.to_string()))?
        } else {
            input.clone()
        };
        block.insert("input".into(), value);
    }
    Ok(Value::Object(block))
}

pub(super) fn image(url: Option<&Value>) -> Result<Value, FetchError> {
    let mut source = Map::new();
    source.insert("type".into(), json!("base64"));
    if let Some(value) = url.filter(|value| !value.is_null()) {
        let data = value
            .as_str()
            .ok_or_else(|| FetchError::unknown("Invalid image data"))?;
        if let Some(media) = data
            .split(';')
            .next()
            .and_then(|prefix| prefix.split(':').nth(1))
        {
            source.insert("media_type".into(), json!(media));
        }
        if let Some(data) = data.split(',').nth(1) {
            source.insert("data".into(), json!(data));
        }
    }
    Ok(json!({"type": "image", "source": source}))
}

fn blocks_mut(message: &mut Value) -> Result<&mut Vec<Value>, FetchError> {
    message
        .get_mut("content")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| FetchError::unknown("Invalid Claude message content"))
}

fn iterable_content(content: Option<Value>) -> Option<Vec<Value>> {
    match content {
        Some(Value::Array(blocks)) => Some(blocks),
        Some(Value::String(text)) => Some(text.chars().map(|text| json!(text)).collect()),
        _ => None,
    }
}

fn move_images(history: Vec<Value>) -> Result<Vec<Value>, FetchError> {
    let last_user = history
        .iter()
        .rposition(|message| message["role"] == "user");
    let mut output = Vec::with_capacity(history.len());
    let mut pending = Vec::new();
    for (index, mut message) in history.into_iter().enumerate() {
        if message["role"] == "assistant" {
            let blocks = blocks_mut(&mut message)?;
            pending.extend(blocks.extract_if(.., |block| block["type"] == "image"));
            output.push(message);
            if !pending.is_empty() && last_user.is_none_or(|last| index > last) {
                output.push(json!({"role": "user", "content": std::mem::take(&mut pending)}));
            }
        } else {
            if message["role"] == "user" && !pending.is_empty() {
                blocks_mut(&mut message)?.append(&mut pending);
            }
            output.push(message);
        }
    }
    Ok(output)
}

pub(super) fn caption_prompt(body: &Value) -> Result<Value, FetchError> {
    let image_data = body
        .get("image")
        .filter(|value| value.is_string())
        .ok_or_else(|| FetchError::unknown("Invalid image data"))?;
    let mut prompt = Map::new();
    prompt.insert("type".into(), json!("text"));
    copy_as(&mut prompt, "text", body, "prompt");
    let mut request = Map::new();
    copy(&mut request, body, "model");
    request.insert("max_tokens".into(), json!(4096));
    request.insert(
        "messages".into(),
        json!([{"role": "user", "content": [image(Some(image_data))?, prompt]}]),
    );
    Ok(Value::Object(request))
}
