use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::{AppState, model_http::FetchError, storage};

use super::super::{copy, copy_as};
use super::{prompt, safety};

const IMAGE_MODELS: &[&str] = &[
    "gemini-2.0-flash-exp",
    "gemini-2.0-flash-exp-image-generation",
    "gemini-2.0-flash-preview-image-generation",
    "gemini-2.5-flash-image-preview",
    "gemini-2.5-flash-image",
    "gemini-3-pro-image",
    "gemini-3.1-flash-image",
];

const NO_SEARCH_MODELS: &[&str] = &[
    "gemini-2.0-flash-lite",
    "gemini-2.0-flash-lite-001",
    "gemini-2.0-flash-lite-preview-02-05",
    "gemini-robotics-er-1.5-preview",
];

pub(super) fn no_prefill_or_sampling(model: &str) -> bool {
    static PATTERN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"gemini-3\.[678]-flash|gemini-3\.5-flash-lite").unwrap());
    PATTERN.is_match(model)
}

pub(super) fn payload(
    app: &AppState,
    body: &mut Value,
    model: &str,
    vertex: bool,
) -> Result<Value, FetchError> {
    let image_modality = storage::truthy(&body["request_images"]) && IMAGE_MODELS.contains(&model);
    let gemma = model.contains("gemma-3");
    let use_system = !image_modality && !gemma && storage::truthy(&body["use_sysprompt"]);
    let prompt = prompt::convert(app, body, model, use_system)?;
    let generation = generation_config(body, model, vertex, image_modality);
    let mut payload = json!({
        "contents": prompt.contents,
        "safetySettings": safety(vertex),
        "generationConfig": generation,
    });
    if !prompt.system.is_empty() {
        payload["systemInstruction"] = json!({"parts": prompt.system});
    }
    if image_modality || gemma {
        return Ok(payload);
    }
    let tools = tool_declarations(body, model)?;
    if !tools.is_empty() {
        payload["tools"] = Value::Array(tools);
        let choice = &body["tool_choice"];
        let config = match choice.as_str() {
            Some("none") => Some(json!({"mode": "NONE"})),
            Some("required") => Some(json!({"mode": "ANY"})),
            Some("auto") => Some(json!({"mode": "AUTO"})),
            _ => choice
                .pointer("/function/name")
                .filter(|name| storage::truthy(name))
                .map(|name| json!({"mode": "ANY", "allowedFunctionNames": [name]})),
        };
        if let Some(config) = config {
            payload["toolConfig"] = json!({"functionCallingConfig": config});
        }
    }
    Ok(payload)
}

fn generation_config(body: &Value, model: &str, vertex: bool, images: bool) -> Map<String, Value> {
    let mut config = Map::new();
    copy_as(&mut config, "maxOutputTokens", body, "max_tokens");
    copy(&mut config, body, "seed");
    if !no_prefill_or_sampling(model) {
        config.insert("candidateCount".into(), json!(1));
        copy(&mut config, body, "temperature");
        copy_as(&mut config, "topP", body, "top_p");
        if storage::truthy(&body["top_k"]) {
            copy_as(&mut config, "topK", body, "top_k");
        }
    }
    if body["stop"]
        .as_array()
        .is_some_and(|stops| !stops.is_empty())
    {
        copy_as(&mut config, "stopSequences", body, "stop");
    }
    let schema = &body["json_schema"];
    let mime = body
        .get("responseMimeType")
        .filter(|mime| !mime.is_null())
        .cloned()
        .or_else(|| storage::truthy(schema).then(|| json!("application/json")));
    if let Some(mime) = mime {
        config.insert("responseMimeType".into(), mime);
    }
    let schema = body
        .get("responseSchema")
        .filter(|schema| !schema.is_null())
        .or_else(|| {
            storage::truthy(schema)
                .then(|| schema.get("value"))
                .flatten()
        });
    if let Some(schema) = schema {
        config.insert("responseSchema".into(), schema.clone());
    }
    if images {
        config.insert("responseModalities".into(), json!(["text", "image"]));
        let ratio = storage::string_coercion(body.get("request_image_aspect_ratio"));
        let size = storage::string_coercion(body.get("request_image_resolution"));
        if !ratio.is_empty() || !size.is_empty() {
            let mut options = Map::new();
            if !size.is_empty() && model.starts_with("gemini-3") {
                options.insert("imageSize".into(), json!(size));
            }
            if !ratio.is_empty() {
                options.insert("aspectRatio".into(), json!(ratio));
            }
            config.insert("imageConfig".into(), Value::Object(options));
        }
    }
    if let Some(thinking) = thinking_config(body, model, vertex) {
        config.insert("thinkingConfig".into(), thinking);
    }
    config
}

fn thinking_config(body: &Value, model: &str, vertex: bool) -> Option<Value> {
    static MODERN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^gemini-3[.0-9]*-(flash|pro)").unwrap());
    static NO_MINIMAL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"gemini-3\.[78]-flash").unwrap());
    static LEGACY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^gemini-2\.5-(flash|pro)").unwrap());
    let effort = storage::string_coercion(body.get("reasoning_effort"));
    let include = storage::truthy(&body["include_reasoning"]);
    if let Some(family) = MODERN.captures(model) {
        let pro = &family[1] == "pro";
        let level = match effort.as_str() {
            "min" if !pro && !NO_MINIMAL.is_match(model) => Some("minimal"),
            "min" | "low" => Some("low"),
            "medium" if pro => Some("low"),
            "medium" => Some("medium"),
            "high" | "max" => Some("high"),
            _ => None,
        };
        let mut config = json!({"includeThoughts": include});
        if let Some(level) = level {
            config["thinkingLevel"] = json!(level);
        }
        return Some(config);
    }
    if !LEGACY.is_match(model) || model.ends_with("-image") || model.ends_with("-image-preview") {
        return None;
    }
    let (min, max) = if model.contains("flash-lite") {
        (512.0, 24_576.0)
    } else if model.contains("flash") {
        (f64::NEG_INFINITY, 24_576.0)
    } else {
        (128.0, 32_768.0)
    };
    let output_tokens = storage::number_coercion(body.get("max_tokens"));
    let budget = match effort.as_str() {
        "auto" => Some(-1),
        "min" if model.contains("flash") => Some(0),
        _ => {
            let budget = match effort.as_str() {
                "low" => (output_tokens * 0.1).floor(),
                "medium" => (output_tokens * 0.25).floor(),
                "high" => (output_tokens * 0.5).floor(),
                "max" => output_tokens,
                _ => 0.0,
            };
            let clamped = budget.clamp(min, max);
            (clamped.is_finite() && clamped.fract() == 0.0).then_some(clamped as i64)
        }
    };
    let mut config = json!({"includeThoughts": include && !(vertex && budget == Some(0))});
    if let Some(budget) = budget {
        config["thinkingBudget"] = json!(budget);
    }
    Some(config)
}

fn tool_declarations(body: &Value, model: &str) -> Result<Vec<Value>, FetchError> {
    let mut functions = Vec::new();
    let mut tools = Vec::new();
    for tool in body["tools"].as_array().into_iter().flatten() {
        if tool.is_null() {
            return Err(FetchError::unknown(
                "Cannot read properties of null (reading 'type')",
            ));
        }
        if tool["type"] == "function" {
            let mut function = tool
                .get("function")
                .filter(|value| !value.is_null())
                .cloned()
                .ok_or_else(|| FetchError::unknown("Invalid Google tool definition"))?;
            if let Some(parameters) = function.get_mut("parameters") {
                if storage::truthy(&parameters["$schema"])
                    && let Some(parameters) = parameters.as_object_mut()
                {
                    parameters.shift_remove("$schema");
                }
                let properties = &parameters["properties"];
                if storage::truthy(properties)
                    && empty_properties(properties)
                    && let Some(fields) = function.as_object_mut()
                {
                    fields.shift_remove("parameters");
                }
            }
            functions.push(function);
        } else if let Some(typ) = tool["type"].as_str()
            && let Some(value) = tool.get(typ).filter(|value| storage::truthy(value))
        {
            let mut custom = Map::new();
            custom.insert(typ.to_owned(), value.clone());
            tools.push(Value::Object(custom));
        }
    }
    if !functions.is_empty() {
        return Ok(vec![json!({"function_declarations": functions})]);
    }
    if storage::truthy(&body["enable_web_search"])
        && !model.contains("learnlm")
        && !NO_SEARCH_MODELS.contains(&model)
    {
        tools.push(json!({"google_search": {}}));
    }
    Ok(tools)
}

fn empty_properties(value: &Value) -> bool {
    match value {
        Value::Object(fields) => fields.is_empty(),
        Value::Array(fields) => fields.is_empty(),
        Value::String(text) => text.is_empty(),
        _ => true,
    }
}
