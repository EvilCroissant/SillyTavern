mod messages;

use axum::{
    Json,
    http::{HeaderMap, HeaderValue, Method, StatusCode},
    response::{Html, IntoResponse, Response},
};
use serde_json::{Map, Value, json};
use url::Url;

use crate::{
    AppState,
    accounts::Profile,
    catalog,
    model_compat::{forward_stream, headers, json_bytes, json_error, parse_failure, select_fields},
    model_http::FetchError,
    storage,
};

use super::{ConnectionError, copy, copy_as, custom, prompt, providers};

const ROOT: &str = "https://api.anthropic.com/v1";
const SECRET_KEY: &str = "api_key_claude";

pub(super) async fn generate(app: &AppState, mut body: Value) -> Result<Response, ConnectionError> {
    let reverse = storage::truthy(&body["reverse_proxy"]);
    let root = if reverse {
        storage::string_coercion(body.get("reverse_proxy"))
    } else {
        ROOT.to_owned()
    };
    let Ok(url) = Url::parse(&root) else {
        return Ok(providers::invalid_url(&root, None));
    };
    let key = if reverse {
        body.get("proxy_password")
            .filter(|key| storage::truthy(key))
            .map(|key| storage::string_coercion(Some(key)))
            .unwrap_or_default()
    } else {
        custom::secret(app, SECRET_KEY, body["secret_id"].as_str())
            .await?
            .unwrap_or_default()
    };
    if key.is_empty() {
        return Err(ConnectionError::Missing);
    }
    Ok(
        send_generation(app, &format!("{url}/messages"), &key, &mut body)
            .await
            .unwrap_or_else(|_| json_error(StatusCode::INTERNAL_SERVER_ERROR)),
    )
}

async fn send_generation(
    app: &AppState,
    url: &str,
    key: &str,
    body: &mut Value,
) -> Result<Response, FetchError> {
    let mut beta = vec!["output-128k-2025-02-19", "context-1m-2025-08-07"];
    let streaming = storage::truthy(&body["stream"]);
    let mut payload = generation_payload(app, body, &mut beta)?;
    let mut headers = request_headers(key)?;
    let beta = HeaderValue::from_str(&beta.join(",")).expect("static Claude beta feature names");
    headers.insert("anthropic-beta", beta);
    super::additional::apply(body, &mut payload, &mut headers)?;
    let reply = app
        .model_http
        .fetch(Method::POST, url, headers, Some(json_bytes(&payload)))
        .await?;
    if streaming {
        return Ok(forward_stream(reply, None).await);
    }
    if !reply.status().is_success() {
        return Ok(json_error(StatusCode::INTERNAL_SERVER_ERROR));
    }
    let mut reply: Value = reply.json().await.map_err(parse_failure)?;
    if reply.is_null() {
        return Ok(json_error(StatusCode::INTERNAL_SERVER_ERROR));
    }
    let text = reply["content"][0]
        .get("text")
        .filter(|text| storage::truthy(text))
        .cloned()
        .unwrap_or_else(|| json!(""));
    let mut result = json!({"choices": [{"message": {"content": text}}]});
    if let Some(content) = reply.get_mut("content") {
        result["content"] = content.take();
    }
    Ok(Json(result).into_response())
}

fn request_headers(key: &str) -> Result<HeaderMap, FetchError> {
    let mut headers = headers("application/json");
    headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    custom::insert_header(&mut headers, "x-api-key", key, true)?;
    Ok(headers)
}

fn generation_payload(
    app: &AppState,
    body: &mut Value,
    beta: &mut Vec<&'static str>,
) -> Result<Value, FetchError> {
    let system_prompt = storage::truthy(&body["use_sysprompt"]);
    let use_tools = body["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty());
    let mut converted = messages::convert(app, body, system_prompt, use_tools)?;
    let model = Model(body["model"].as_str().unwrap_or_default());
    let claude5 = model.contains(&["opus-5", "sonnet-5", "haiku-5", "fable"]);
    let native_json = model.contains(&[
        "fable-5-1",
        "fable-5-2",
        "opus-5-5",
        "sonnet-5-5",
        "haiku-5-5",
    ]);
    let thinking = claude5 || model.starts(&["3-7", "opus-4", "sonnet-4", "haiku-4-5"]);
    let newest = claude5 || model.starts(&["opus-4-7", "opus-4-8"]);
    let current = model.starts(&["opus-4-6", "sonnet-4-6"]);
    let adaptive = newest
        || current && catalog::config_bool(&app.config, "claude.enableAdaptiveThinking", true);

    let mut request = select_fields(
        body,
        &[
            "model",
            "max_tokens",
            "temperature",
            "top_p",
            "top_k",
            "stream",
        ],
    );
    request.insert(
        "stop_sequences".into(),
        json!(body["stop"].as_array().map_or(&[][..], Vec::as_slice)),
    );
    let cache = catalog::config_bool(&app.config, "claude.enableSystemPromptCache", false);
    let ttl = if catalog::config_bool(&app.config, "claude.extendedTTL", false) {
        "1h"
    } else {
        "5m"
    };
    if system_prompt {
        if cache && let Some(last) = converted.system.last_mut() {
            last["cache_control"] = ephemeral(ttl);
        }
        request.insert("system".into(), Value::Array(converted.system));
    }

    let mut tools = Vec::new();
    if use_tools {
        beta.push("tools-2024-05-16");
        let mut choice = Map::new();
        copy_as(&mut choice, "type", body, "tool_choice");
        request.insert("tool_choice".into(), Value::Object(choice));
        for tool in body["tools"].as_array().into_iter().flatten() {
            if tool.is_null() {
                return Err(FetchError::unknown("Invalid Claude tool definition"));
            }
            if tool["type"] == "function" {
                tools.push(tool_definition(tool)?);
            }
        }
        if cache && let Some(last) = tools.last_mut() {
            last["cache_control"] = ephemeral(ttl);
        }
    }
    if storage::truthy(&body["json_schema"]) {
        let schema = &body["json_schema"];
        if native_json {
            let mut format = Map::new();
            format.insert("type".into(), json!("json_schema"));
            copy_as(&mut format, "schema", schema, "value");
            output_config(&mut request)["format"] = Value::Object(format);
        } else {
            let mut tool = Map::new();
            copy(&mut tool, schema, "name");
            copy_as(&mut tool, "input_schema", schema, "value");
            let desc = schema
                .get("description")
                .filter(|value| storage::truthy(value))
                .cloned()
                .unwrap_or_else(|| json!("Well-formed JSON object"));
            tool.insert("description".into(), desc);
            tools.push(Value::Object(tool));
            let mut choice = Map::new();
            choice.insert("type".into(), json!("tool"));
            copy(&mut choice, schema, "name");
            request.insert("tool_choice".into(), Value::Object(choice));
        }
    }
    let web_search =
        storage::truthy(&body["enable_web_search"]) && (thinking || model.starts(&["3-5"]));
    if web_search {
        tools.insert(
            0,
            json!({"type": "web_search_20250305", "name": "web_search"}),
        );
    }
    if use_tools || !tools.is_empty() {
        request.insert("tools".into(), Value::Array(tools));
    }
    let depth = catalog::config_number(&app.config, "claude.cachingAtDepth", -1.0);
    let cache_depth = depth >= 0.0 && depth.fract() == 0.0;
    if cache_depth {
        cache_at_depth(&mut converted.history, depth as usize, ttl)?;
    }
    if cache || cache_depth {
        beta.extend(["prompt-caching-2024-07-31", "extended-cache-ttl-2025-04-11"]);
    }

    let limited = model.starts(&[
        "opus-4-1",
        "sonnet-4-5",
        "haiku-4-5",
        "opus-4-5",
        "opus-4-6",
        "sonnet-4-6",
    ]);
    if limited {
        let field = if storage::number_coercion(body.get("top_p")) < 1.0 {
            "temperature"
        } else {
            "top_p"
        };
        request.shift_remove(field);
    }
    if newest {
        remove_sampling(&mut request);
    }
    let present = if thinking {
        set_thinking(&mut request, body, adaptive, newest, claude5)
    } else {
        false
    };
    if (present || current || newest)
        && let Some(last) = converted
            .history
            .last_mut()
            .filter(|message| message["role"] == "assistant")
    {
        last["role"] = json!("user");
    }
    let verbosity = newest || current || model.starts(&["opus-4-5"]);
    if verbosity
        && storage::truthy(&body["verbosity"])
        && !request
            .get("output_config")
            .is_some_and(|output| storage::truthy(&output["effort"]))
    {
        beta.push("effort-2025-11-24");
        output_config(&mut request)["effort"] = body["verbosity"].clone();
    }
    request.insert("messages".into(), Value::Array(converted.history));
    Ok(Value::Object(request))
}

#[derive(Clone, Copy)]
struct Model<'a>(&'a str);

impl Model<'_> {
    fn starts(self, models: &[&str]) -> bool {
        self.0
            .strip_prefix("claude-")
            .is_some_and(|suffix| models.iter().any(|model| suffix.starts_with(model)))
    }

    fn contains(self, models: &[&str]) -> bool {
        self.0.match_indices("claude-").any(|(index, prefix)| {
            models
                .iter()
                .any(|model| self.0[index + prefix.len()..].starts_with(model))
        })
    }
}

fn output_config(request: &mut Map<String, Value>) -> &mut Value {
    request.entry("output_config").or_insert_with(|| json!({}))
}

fn tool_definition(tool: &Value) -> Result<Value, FetchError> {
    let function = tool
        .get("function")
        .filter(|value| !value.is_null())
        .ok_or_else(|| FetchError::unknown("Invalid Claude tool definition"))?;
    let mut definition = Map::new();
    copy(&mut definition, function, "name");
    copy(&mut definition, function, "description");
    if let Some(schema) = function.get("parameters") {
        let mut wrapped = json!({"value": schema});
        prompt::flatten_schema(&mut wrapped)?;
        definition.insert("input_schema".into(), wrapped["value"].take());
    }
    Ok(Value::Object(definition))
}

fn ephemeral(ttl: &str) -> Value {
    json!({"type": "ephemeral", "ttl": ttl})
}

fn cache_at_depth(messages: &mut [Value], depth: usize, ttl: &str) -> Result<(), FetchError> {
    let mut last_role = Some(json!(""));
    let mut current_depth = 0;
    let limit = depth.saturating_add(2);
    for message in messages
        .iter_mut()
        .rev()
        .skip_while(|message| message["role"] == "assistant")
    {
        let role = message.get("role").cloned();
        if role == last_role {
            continue;
        }
        if current_depth == depth || current_depth == limit {
            let block = message
                .get_mut("content")
                .and_then(Value::as_array_mut)
                .and_then(|content| content.last_mut())
                .and_then(Value::as_object_mut)
                .ok_or_else(|| FetchError::unknown("Missing Claude cache block"))?;
            block.insert("cache_control".into(), ephemeral(ttl));
        }
        if current_depth == limit {
            break;
        }
        last_role = role;
        current_depth += 1;
    }
    Ok(())
}

fn remove_sampling(request: &mut Map<String, Value>) {
    for field in ["temperature", "top_p", "top_k"] {
        request.shift_remove(field);
    }
}

fn set_thinking(
    request: &mut Map<String, Value>,
    body: &Value,
    adaptive: bool,
    newest: bool,
    claude5: bool,
) -> bool {
    let effort = &body["reasoning_effort"];
    let include = storage::truthy(&body["include_reasoning"]);
    if adaptive {
        let mapped = match effort.as_str() {
            Some("min" | "low") => "low",
            Some(value @ ("medium" | "high" | "max")) => value,
            Some("auto") if claude5 && include => {
                request.insert(
                    "thinking".into(),
                    json!({"type": "adaptive", "display": "summarized"}),
                );
                return true;
            }
            _ => return false,
        };
        let mut thinking = json!({"type": "adaptive"});
        if newest && include {
            thinking["display"] = json!("summarized");
        }
        request.insert("thinking".into(), thinking);
        output_config(request)["effort"] = json!(mapped);
        request.shift_remove("top_k");
        return true;
    }
    if !storage::truthy(effort) || effort == "auto" {
        return false;
    }
    let max = storage::number_coercion(body.get("max_tokens"));
    let budget = match effort.as_str() {
        Some("low") => max * 0.1,
        Some("medium") => max * 0.25,
        Some("high") => max * 0.5,
        Some("max") => max * 0.95,
        _ => 1_024.0,
    };
    if budget.is_nan() {
        return false;
    }
    let mut budget = budget.floor().max(1_024.0);
    if !storage::truthy(&body["stream"]) {
        budget = budget.min(21_333.0);
    }
    if !budget.is_finite() {
        return false;
    }
    if max <= 1_024.0 {
        let max = if let Some(value) = body["max_tokens"].as_str() {
            json!(format!("{value}1024"))
        } else {
            json!(max + 1_024.0)
        };
        request.insert("max_tokens".into(), max);
    }
    request.insert(
        "thinking".into(),
        json!({"type": "enabled", "budget_tokens": budget as i64}),
    );
    remove_sampling(request);
    true
}

pub async fn caption(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    caption_result(&app, &body).await.unwrap_or_else(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Html("Internal server error"),
        )
            .into_response()
    })
}

async fn caption_result(app: &AppState, body: &Value) -> Result<Response, FetchError> {
    let (url, key) = if storage::truthy(&body["reverse_proxy"]) {
        (
            storage::string_coercion(body.get("reverse_proxy")),
            storage::string_coercion(body.get("proxy_password")),
        )
    } else {
        (
            ROOT.to_owned(),
            custom::secret(app, SECRET_KEY, None)
                .await?
                .unwrap_or_default(),
        )
    };
    let prompt = messages::caption_prompt(body)?;
    let reply = app
        .model_http
        .fetch(
            Method::POST,
            &format!("{url}/messages"),
            request_headers(&key)?,
            Some(json_bytes(&prompt)),
        )
        .await?;
    if !reply.status().is_success() {
        return Ok(json_error(reply.status()));
    }
    let mut reply: Value = reply.json().await.map_err(parse_failure)?;
    let first = reply
        .get_mut("content")
        .and_then(|content| content.get_mut(0))
        .filter(|value| !value.is_null())
        .ok_or_else(|| FetchError::unknown("Missing Claude caption content"))?;
    let caption = first
        .get_mut("text")
        .filter(|value| storage::truthy(value))
        .map(Value::take);
    Ok(match caption {
        Some(caption) => Json(json!({"caption": caption})).into_response(),
        None => (StatusCode::INTERNAL_SERVER_ERROR, Html("No caption found")).into_response(),
    })
}
