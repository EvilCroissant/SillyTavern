use std::collections::HashMap;

use serde_json::{Map, Value, json};

use crate::{AppState, catalog, model_http::FetchError, storage};

use super::super::{copy, prompt::Names};
use super::config::no_prefill_or_sampling;

pub(super) struct Prompt {
    pub(super) contents: Vec<Value>,
    pub(super) system: Vec<Value>,
}

pub(super) fn convert(
    app: &AppState,
    body: &mut Value,
    model: &str,
    use_system: bool,
) -> Result<Prompt, FetchError> {
    let names = Names::from_body(body);
    let Some(messages) = body.get_mut("messages") else {
        return Err(FetchError::unknown(
            "Cannot read properties of undefined (reading 'forEach')",
        ));
    };
    let Value::Array(messages) = messages else {
        return Err(FetchError::unknown(if messages.is_null() {
            "Cannot read properties of null (reading 'forEach')"
        } else {
            "messages.forEach is not a function"
        }));
    };
    let gemini3 = model.contains("gemini-3");
    let signature_mode = catalog::config_bool(&app.config, "gemini.thoughtSignatures", true);
    let supports_signatures = gemini3 || model.contains("gemini-2.5");
    let no_prefill = no_prefill_or_sampling(model);
    let mut messages = std::mem::take(messages).into_iter().peekable();
    let mut system = Vec::new();
    if use_system {
        while messages.len() > 1
            && messages
                .peek()
                .is_some_and(|message| message["role"] == "system")
        {
            let Some(Value::Object(mut message)) = messages.next() else {
                return Err(FetchError::unknown("Invalid Google system message"));
            };
            names.prefix_example(&mut message)?;
            let mut part = Map::new();
            if let Some(text) = message.shift_remove("content") {
                part.insert("text".into(), text);
            }
            system.push(Value::Object(part));
        }
    }
    let mut tool_names = HashMap::new();
    let count = messages.len();
    let mut turns: Vec<Turn> = Vec::new();
    for (index, message) in messages.enumerate() {
        let Value::Object(mut message) = message else {
            return Err(FetchError::unknown("Invalid Google prompt message"));
        };
        let role = match message.shift_remove("role") {
            Some(role) if role == "system" || role == "tool" => Some(json!("user")),
            Some(role) if role == "assistant" => Some(json!(if no_prefill && index + 1 == count {
                "user"
            } else {
                "model"
            })),
            role => role,
        };
        let source = normalized_content(message.shift_remove("content"), &message);
        let name = message.get("name");
        let mut parts = Vec::new();
        for mut part in source {
            match part["type"].as_str() {
                Some("text") => {
                    if let Some(name) = name {
                        names.prefix_named_text(name, &mut part)?;
                    }
                    let mut text = Map::new();
                    copy(&mut text, &part, "text");
                    parts.push(Value::Object(text));
                }
                Some("tool_call_id") => parts.push(tool_response(&part, &tool_names)),
                Some("tool_calls") => convert_tools(&part, &mut tool_names, &mut parts)?,
                Some("image_url") => {
                    add_media(&mut parts, &part["image_url"], "image/png", gemini3)?
                }
                Some("video_url") => {
                    add_media(&mut parts, &part["video_url"], "video/mp4", gemini3)?
                }
                Some("audio_url") => {
                    add_media(&mut parts, &part["audio_url"], "audio/mpeg", false)?
                }
                _ if part.is_null() => {
                    return Err(FetchError::unknown(
                        "Cannot read properties of null (reading 'type')",
                    ));
                }
                _ => {}
            }
        }
        if supports_signatures {
            let text_signature = message
                .get("signature")
                .filter(|value| signature_mode && storage::truthy(value));
            let image_model_turn =
                model.contains("-image") && role.as_ref().is_some_and(|role| role == "model");
            for part in &mut parts {
                if part["text"].is_string()
                    && let Some(signature) = text_signature
                {
                    part["thoughtSignature"] = signature.clone();
                } else if gemini3
                    && ((storage::truthy(&part["functionCall"])
                        && !storage::truthy(&part["thoughtSignature"]))
                        || (image_model_turn
                            && (part["text"].is_string() || storage::truthy(&part["inlineData"]))))
                {
                    part["thoughtSignature"] = json!("skip_thought_signature_validator");
                }
            }
        }
        if let Some(previous) = turns
            .last_mut()
            .filter(|previous| same_role(previous.role.as_ref(), role.as_ref()))
        {
            previous.merge(parts);
        } else {
            turns.push(Turn {
                role,
                parts,
                text_alias: None,
            });
        }
    }
    Ok(Prompt {
        system,
        contents: turns.into_iter().map(Turn::into_value).collect(),
    })
}

fn normalized_content(content: Option<Value>, message: &Map<String, Value>) -> Vec<Value> {
    if let Some(Value::Array(parts)) = content {
        return parts;
    }
    if let Some(calls) = message
        .get("tool_calls")
        .and_then(Value::as_array)
        .filter(|calls| !calls.is_empty())
    {
        return vec![json!({"type": "tool_calls", "tool_calls": calls})];
    }
    let text = content
        .as_ref()
        .filter(|value| !value.is_null())
        .map(|value| storage::string_coercion(Some(value)))
        .unwrap_or_default();
    if let Some(id) = message
        .get("tool_call_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        vec![json!({"type": "tool_call_id", "tool_call_id": id, "content": text})]
    } else {
        vec![json!({"type": "text", "text": text})]
    }
}

fn tool_response(part: &Value, tool_names: &HashMap<String, Value>) -> Value {
    let id = storage::string_coercion(part.get("tool_call_id"));
    let name = tool_names
        .get(&id)
        .filter(|name| !name.is_null())
        .cloned()
        .unwrap_or_else(|| json!("unknown"));
    let mut response = Map::new();
    response.insert("name".into(), name.clone());
    copy(&mut response, part, "content");
    json!({"functionResponse": {"name": name, "response": response}})
}

fn convert_tools(
    part: &Value,
    names: &mut HashMap<String, Value>,
    parts: &mut Vec<Value>,
) -> Result<(), FetchError> {
    let calls = part["tool_calls"]
        .as_array()
        .ok_or_else(|| FetchError::unknown("part.tool_calls.forEach is not a function"))?;
    for call in calls {
        let function = call
            .get("function")
            .filter(|value| !value.is_null())
            .ok_or_else(|| FetchError::unknown("Invalid Google function call"))?;
        let mut params = Map::new();
        copy(&mut params, function, "name");
        if let Some(args) = function.get("arguments") {
            let decoded = serde_json::from_str::<Value>(&storage::string_coercion(Some(args)))
                .ok()
                .filter(|value| !value.is_null())
                .unwrap_or_else(|| args.clone());
            params.insert("args".into(), decoded);
        }
        let mut block = json!({"functionCall": params});
        if let Some(signature) = call.get("signature").filter(|value| storage::truthy(value)) {
            block["thoughtSignature"] = signature.clone();
        }
        parts.push(block);
        names.insert(
            storage::string_coercion(call.get("id")),
            function["name"].clone(),
        );
    }
    Ok(())
}

fn add_media(
    parts: &mut Vec<Value>,
    source: &Value,
    default_mime: &str,
    media_resolution: bool,
) -> Result<(), FetchError> {
    let url = &source["url"];
    if !storage::truthy(url) {
        return Ok(());
    }
    let url = url
        .as_str()
        .ok_or_else(|| FetchError::unknown("url.startsWith is not a function"))?;
    let Some(url) = url.strip_prefix("data:") else {
        return Ok(());
    };
    let mut components = url.split(',');
    let header = components.next().unwrap_or_default();
    let mime = header
        .split(';')
        .next()
        .filter(|mime| !mime.is_empty())
        .unwrap_or(default_mime);
    let mut part = json!({"inlineData": {"mimeType": mime}});
    if let Some(data) = components.next() {
        part["inlineData"]["data"] = json!(data);
    }
    if media_resolution {
        let level = match source["detail"].as_str() {
            Some("low") => Some("media_resolution_low"),
            Some("high") => Some("media_resolution_high"),
            _ => None,
        };
        if let Some(level) = level {
            part["mediaResolution"] = json!({"level": level});
        }
    }
    parts.push(part);
    Ok(())
}

fn same_role(left: Option<&Value>, right: Option<&Value>) -> bool {
    match (left, right) {
        (Some(Value::Array(_) | Value::Object(_)), _)
        | (_, Some(Value::Array(_) | Value::Object(_))) => false,
        _ => left == right,
    }
}

struct Turn {
    role: Option<Value>,
    parts: Vec<Value>,
    text_alias: Option<usize>,
}

impl Turn {
    fn merge(&mut self, parts: Vec<Value>) {
        let mut first_text = self.parts.iter().position(|part| part["text"].is_string());
        for part in parts {
            let keep_separately = [
                "inlineData",
                "functionCall",
                "functionResponse",
                "thoughtSignature",
                "mediaResolution",
            ]
            .iter()
            .any(|key| storage::truthy(&part[*key]));
            if storage::truthy(&part["text"]) {
                if let Some(index) = first_text
                    && let Value::String(combined) = &mut self.parts[index]["text"]
                {
                    combined.push_str("\n\n");
                    combined.push_str(&storage::string_coercion(part.get("text")));
                    if let Some(alias) = self.text_alias {
                        self.parts[alias]["text"] = Value::String(combined.clone());
                    }
                } else {
                    if part["text"].is_string() {
                        first_text = Some(self.parts.len());
                        if keep_separately {
                            // Node inserts the same signed text block twice when no prior text exists.
                            self.text_alias = Some(self.parts.len() + 1);
                        }
                    }
                    if !keep_separately {
                        self.parts.push(part);
                        continue;
                    }
                    self.parts.push(part.clone());
                }
            }
            if keep_separately {
                self.parts.push(part);
            }
        }
    }

    fn into_value(self) -> Value {
        let mut turn = json!({"parts": self.parts});
        if let Some(role) = self.role {
            turn["role"] = role;
        }
        turn
    }
}
