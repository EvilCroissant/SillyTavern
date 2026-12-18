use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex},
    time::Duration,
};

use axum::http::{HeaderMap, HeaderValue, Method};
use serde_json::{Map, Value, json};

use crate::{AppState, catalog, model_compat::headers, model_http::FetchError, storage};

use super::{copy, copy_as, positive, prompt, response_format};

pub async fn parameters(
    app: &AppState,
    body: &mut Value,
    params: &mut Map<String, Value>,
) -> Result<(), FetchError> {
    match body["middleout"].as_str() {
        Some("on") => {
            params.insert("transforms".into(), json!(["middle-out"]));
        }
        Some("off") => {
            params.insert("transforms".into(), json!([]));
        }
        _ => {}
    }
    params.insert(
        "plugins".into(),
        if storage::truthy(&body["enable_web_search"]) {
            json!([{"id":"web"}])
        } else {
            json!([])
        },
    );
    let mut reasoning = json!({"exclude": !storage::truthy(&body["include_reasoning"])});
    if storage::truthy(&body["reasoning_effort"]) {
        reasoning["effort"] = body["reasoning_effort"].clone();
    }
    params.insert("reasoning".into(), reasoning);
    if positive(&body["logprobs"]) {
        params.insert("logprobs".into(), json!(true));
        copy_as(params, "top_logprobs", body, "logprobs");
    }
    for field in ["min_p", "top_a", "repetition_penalty"] {
        copy(params, body, field);
    }
    let mut provider = Map::new();
    if let Some(providers) = body["provider"]
        .as_array()
        .filter(|providers| !providers.is_empty())
    {
        provider.insert(
            "allow_fallbacks".into(),
            body.get("allow_fallbacks")
                .filter(|value| !value.is_null())
                .cloned()
                .unwrap_or_else(|| json!(true)),
        );
        provider.insert("order".into(), json!(providers));
    }
    if let Some(quantizations) = body["quantizations"]
        .as_array()
        .filter(|value| !value.is_empty())
    {
        provider.insert("quantizations".into(), json!(quantizations));
    }
    if !provider.is_empty() {
        params.insert("provider".into(), Value::Object(provider));
    }
    if storage::truthy(&body["use_fallback"]) {
        params.insert("route".into(), json!("fallback"));
    }
    if storage::truthy(&body["verbosity"]) {
        copy(params, body, "verbosity");
    }
    if storage::truthy(&body["json_schema"]) {
        params.insert(
            "response_format".into(),
            response_format(&body["json_schema"], false),
        );
    }
    let model = body["model"].as_str().unwrap_or_default().to_owned();
    let claude = model.starts_with("anthropic/claude");
    let gemini = model.contains("google/gemini");
    let cacheable = gemini && cacheable_gemini(app, &model).await;
    if let Some(messages) = body.get_mut("messages") {
        prompt::embed_audio(messages);
        if let Some(messages) = messages.as_array_mut() {
            add_signatures(app, messages, &model);
            let (enable_system_cache, depth, ttl) = claude_cache_config(app);
            if claude && enable_system_cache {
                cache_system(messages, Some(ttl));
            }
            if claude && let Some(depth) = depth {
                cache_depth(messages, depth, ttl)?;
            }
            if cacheable
                && catalog::config_bool(&app.config, "gemini.enableSystemPromptCache", false)
            {
                cache_system(messages, None);
            }
        }
    }
    if gemini {
        params.insert(
            "safety_settings".into(),
            json!(
                [
                    "HARM_CATEGORY_HARASSMENT",
                    "HARM_CATEGORY_HATE_SPEECH",
                    "HARM_CATEGORY_SEXUALLY_EXPLICIT",
                    "HARM_CATEGORY_DANGEROUS_CONTENT",
                    "HARM_CATEGORY_CIVIC_INTEGRITY",
                ]
                .map(|category| json!({"category": category, "threshold": "OFF"}))
            ),
        );
    }
    Ok(())
}

pub fn nano_parameters(
    app: &AppState,
    body: &mut Value,
    params: &mut Map<String, Value>,
    headers: &mut HeaderMap,
) -> Result<(), FetchError> {
    if storage::truthy(&body["nanogpt_provider"]) {
        let provider = storage::string_coercion(body.get("nanogpt_provider"));
        headers.insert(
            "x-provider",
            HeaderValue::from_str(&provider)
                .map_err(|_| FetchError::unknown("Invalid header value"))?,
        );
    }
    if storage::truthy(&body["nanogpt_payg_override"]) {
        headers.insert("x-billing-mode", HeaderValue::from_static("paygo"));
        params.insert("billing_mode".into(), json!("paygo"));
    }
    let model = storage::string_coercion(body.get("model"));
    if storage::truthy(&body["enable_web_search"]) && !model.ends_with(":online") {
        body["model"] = json!(format!("{model}:online"));
    }
    for field in ["min_p", "top_a", "repetition_penalty"] {
        copy(params, body, field);
    }
    if storage::truthy(&body["reasoning_effort"]) {
        let effort = match body["reasoning_effort"].as_str() {
            Some("min") => Some("none"),
            Some("low") => Some("minimal"),
            Some("medium") => Some("low"),
            Some("high") => Some("medium"),
            Some("max") => Some("high"),
            _ => None,
        };
        params.insert(
            "reasoning".into(),
            effort.map_or_else(|| json!({}), |effort| json!({"effort": effort})),
        );
    }
    let claude = model
        .split('/')
        .any(|model| model.starts_with("claude-") || model.starts_with("claude_"));
    if claude {
        let (system, depth, ttl) = claude_cache_config(app);
        if let Some(depth) = depth
            && let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut)
        {
            if system {
                cache_system(messages, Some(ttl));
            }
            cache_depth(messages, depth, ttl)?;
        }
        if system || depth.is_some() {
            params.insert("cache_control".into(), json!({"enabled": true, "ttl": ttl}));
        }
    }
    Ok(())
}

async fn cacheable_gemini(app: &AppState, model: &str) -> bool {
    static CACHE: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
    if CACHE.lock().unwrap().contains(model) {
        return true;
    }
    let cacheable = tokio::time::timeout(Duration::from_secs(5), async {
        let mut accept = headers("");
        accept.insert("accept", HeaderValue::from_static("application/json"));
        let response = app
            .model_http
            .fetch(
                Method::GET,
                "https://openrouter.ai/api/v1/models",
                accept,
                None,
            )
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        let response = response.json::<Value>().await.ok()?;
        let provider = response["data"]
            .as_array()?
            .iter()
            .find(|record| record["id"] == model)?;
        Some(!provider["pricing"]["input_cache_write"].is_null())
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_default();
    if cacheable {
        CACHE.lock().unwrap().insert(model.to_owned());
    }
    cacheable
}

pub(super) fn cache_electronhub(app: &AppState, body: &mut Value) -> Result<(), FetchError> {
    if body["model"]
        .as_str()
        .is_some_and(|model| model.starts_with("claude-"))
        && let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut)
    {
        let (system, depth, ttl) = claude_cache_config(app);
        if system {
            cache_system(messages, Some(ttl));
        }
        if let Some(depth) = depth {
            cache_depth(messages, depth, ttl)?;
        }
    }
    Ok(())
}

fn claude_cache_config(app: &AppState) -> (bool, Option<usize>, &'static str) {
    let depth = catalog::config_number(&app.config, "claude.cachingAtDepth", -1.0);
    let depth =
        (depth.is_finite() && depth >= 0.0 && depth.fract() == 0.0).then_some(depth as usize);
    (
        catalog::config_bool(&app.config, "claude.enableSystemPromptCache", false),
        depth,
        if catalog::config_bool(&app.config, "claude.extendedTTL", false) {
            "1h"
        } else {
            "5m"
        },
    )
}

fn cache_system(messages: &mut [Value], ttl: Option<&str>) {
    let Some(message) = messages
        .iter_mut()
        .find(|message| message["role"] == "system")
    else {
        return;
    };
    if storage::truthy(&message["cache_control"]) {
        return;
    }
    let Some(content) = message.get_mut("content") else {
        return;
    };
    let control = if let Some(ttl) = ttl {
        json!({"type":"ephemeral", "ttl": ttl})
    } else {
        json!({"type":"ephemeral"})
    };
    match content {
        Value::Array(parts)
            if !parts
                .iter()
                .any(|part| storage::truthy(&part["cache_control"])) =>
        {
            if let Some(text) = parts.iter_mut().rev().find(|part| part["type"] == "text") {
                text["cache_control"] = control;
            }
        }
        Value::String(text) => {
            *content = json!([{"type":"text", "text": text, "cache_control": control}])
        }
        _ => {}
    }
}

fn cache_depth(messages: &mut [Value], depth: usize, ttl: &str) -> Result<(), FetchError> {
    let mut passed_prefill = false;
    let mut index = 0;
    let mut previous = Some(json!(""));
    for message in messages.iter_mut().rev() {
        let role = message.get("role");
        if !passed_prefill && role.is_some_and(|role| role == "assistant") {
            continue;
        }
        passed_prefill = true;
        if role.is_some_and(|role| role == "system") || role == previous.as_ref() {
            continue;
        }
        previous = role.cloned();
        if (index == depth || index == depth.saturating_add(2))
            && let Some(content) = message.get_mut("content")
        {
            let control = json!({"type": "ephemeral", "ttl": ttl});
            if let Value::String(text) = content {
                *content = json!([{"type":"text", "text": text, "cache_control": control}]);
            } else if let Some(last) = content.as_array_mut().and_then(|parts| parts.last_mut()) {
                let last = last
                    .as_object_mut()
                    .ok_or_else(|| FetchError::unknown("Invalid cacheable content part"))?;
                last.insert("cache_control".into(), control);
            }
        }
        if index == depth.saturating_add(2) {
            break;
        }
        index += 1;
    }
    Ok(())
}

fn add_signatures(app: &AppState, messages: &mut [Value], model: &str) {
    let format = [
        ("google/gemini", "google-gemini-v1"),
        ("anthropic/claude", "anthropic-claude-v1"),
        ("openai/gpt", "openai-responses-v1"),
        ("x-ai/grok", "xai-responses-v1"),
    ]
    .into_iter()
    .find_map(|(needle, format)| model.contains(needle).then_some(format))
    .unwrap_or("unknown");
    let enabled = catalog::config_bool(&app.config, "gemini.thoughtSignatures", true);
    for message in messages.iter_mut().filter_map(Value::as_object_mut) {
        let mut details = Vec::new();
        let mut add = |signature: String, id: Option<&Value>| {
            if signature.is_empty() {
                return;
            }
            let index = details.len();
            let id = id
                .filter(|id| storage::truthy(id))
                .cloned()
                .unwrap_or_else(|| json!(format!("signature-{index}")));
            details.push(json!({"index": index, "id": id, "type":"reasoning.encrypted", "data": signature, "format": format}));
        };
        if message.get("signature").is_some_and(Value::is_string)
            && let Some(Value::String(signature)) = message.shift_remove("signature")
            && enabled
        {
            add(signature, None);
        }
        if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
            for tool in calls.iter_mut().filter_map(Value::as_object_mut) {
                if tool.get("signature").is_some_and(Value::is_string)
                    && let Some(Value::String(signature)) = tool.shift_remove("signature")
                {
                    add(signature, tool.get("id"));
                }
            }
        }
        if !details.is_empty() {
            message.insert("reasoning_details".into(), json!(details));
        }
    }
}
