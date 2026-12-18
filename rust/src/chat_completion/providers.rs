use axum::{
    Json,
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};
use url::Url;

use crate::{
    AppState,
    model_compat::{
        forward_stream, headers, json_bytes, json_error, parse_failure, select_fields,
        send_json_value,
    },
    model_http::FetchError,
    storage,
};

use super::{
    ConnectionError, copy, copy_as, custom, json_object, positive, prompt, response_format,
    thinking,
};

#[derive(Clone, Copy)]
pub enum Provider {
    Mistral,
    DeepSeek,
    Xai,
    Chutes,
    ElectronHub,
    Aimlapi,
    Minimax,
    Ai21,
    Cohere,
}

impl Provider {
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "mistralai" => Some(Self::Mistral),
            "deepseek" => Some(Self::DeepSeek),
            "xai" => Some(Self::Xai),
            "chutes" => Some(Self::Chutes),
            "electronhub" => Some(Self::ElectronHub),
            "aimlapi" => Some(Self::Aimlapi),
            "minimax" => Some(Self::Minimax),
            "ai21" => Some(Self::Ai21),
            "cohere" => Some(Self::Cohere),
            _ => None,
        }
    }

    pub async fn generate(
        self,
        app: &AppState,
        mut body: Value,
    ) -> Result<Response, ConnectionError> {
        let (root, category) = match self {
            Self::Mistral => ("https://api.mistral.ai/v1", "api_key_mistralai"),
            Self::DeepSeek => ("https://api.deepseek.com/beta", "api_key_deepseek"),
            Self::Xai => ("https://api.x.ai/v1", "api_key_xai"),
            Self::Chutes => ("https://llm.chutes.ai/v1", "api_key_chutes"),
            Self::ElectronHub => ("https://api.electronhub.ai/v1", "api_key_electronhub"),
            Self::Aimlapi => ("https://api.aimlapi.com/v1", "api_key_aimlapi"),
            Self::Minimax if body["minimax_endpoint"] == "cn" => {
                ("https://api.minimaxi.com/v1", "api_key_minimax")
            }
            Self::Minimax => ("https://api.minimax.io/v1", "api_key_minimax"),
            Self::Ai21 => ("https://api.ai21.com/studio/v1", "api_key_ai21"),
            Self::Cohere => ("https://api.cohere.ai/v2", "api_key_cohere"),
        };
        let via_proxy = matches!(self, Self::Mistral | Self::DeepSeek | Self::Xai)
            && storage::truthy(&body["reverse_proxy"]);
        let root = if via_proxy {
            storage::string_coercion(body.get("reverse_proxy"))
        } else {
            root.to_owned()
        };
        let Ok(url) = Url::parse(&root) else {
            return Ok(invalid_url(&root, None));
        };
        let secret;
        let key = if via_proxy {
            body.get("proxy_password")
        } else {
            secret = json!(
                custom::secret(app, category, body["secret_id"].as_str())
                    .await?
                    .unwrap_or_default()
            );
            Some(&secret)
        };
        if (matches!(self, Self::Mistral) || !via_proxy) && !key.is_some_and(storage::truthy) {
            return Err(ConnectionError::Missing);
        }
        let key = storage::string_coercion(key);

        let result = async {
            let mut headers = headers("application/json");
            custom::bearer(&mut headers, &key)?;
            let streaming = storage::truthy(&body["stream"]);
            let payload = match self {
                Self::Mistral => mistral(app, &mut body),
                Self::DeepSeek => deepseek(app, &mut body),
                Self::Xai => xai(&mut body),
                Self::Chutes | Self::ElectronHub | Self::Aimlapi => {
                    if matches!(self, Self::Aimlapi) {
                        super::add_referrer(&mut headers);
                    }
                    hosted_payload(app, &mut body, self)
                }
                Self::Minimax => minimax(app, &mut body),
                Self::Ai21 => {
                    headers.insert(
                        "accept",
                        axum::http::HeaderValue::from_static("application/json"),
                    );
                    ai21(app, &mut body)
                }
                Self::Cohere => cohere(app, &mut body),
            }?;
            let mut payload = Value::Object(payload);
            super::additional::apply(&body, &mut payload, &mut headers)?;
            let path = if matches!(self, Self::Cohere) {
                "chat"
            } else {
                "chat/completions"
            };
            send(app, &format!("{url}/{path}"), headers, payload, streaming).await
        }
        .await;
        Ok(result.unwrap_or_else(|_| json_error(StatusCode::OK)))
    }
}

pub(super) fn invalid_url(input: &str, base: Option<&str>) -> Response {
    let mut detail = json!({"message": "Invalid URL", "code": "ERR_INVALID_URL", "input": input});
    if let Some(base) = base {
        detail["base"] = json!(base);
    }
    (StatusCode::BAD_GATEWAY, Json(json!({"error": detail}))).into_response()
}

fn tool_options(body: &Value, request: &mut Map<String, Value>) {
    if body["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty())
    {
        copy(request, body, "tools");
        copy(request, body, "tool_choice");
    }
}

fn set_stop(body: &Value, request: &mut Map<String, Value>) {
    if body["stop"]
        .as_array()
        .is_some_and(|stops| !stops.is_empty())
    {
        copy(request, body, "stop");
    }
}

fn logprobs(body: &Value, request: &mut Map<String, Value>) {
    if positive(&body["logprobs"]) {
        request.insert("logprobs".into(), json!(true));
        copy_as(request, "top_logprobs", body, "logprobs");
    }
}

fn mistral(app: &AppState, body: &mut Value) -> Result<Map<String, Value>, FetchError> {
    prompt::mistral(app, body)?;
    let mut request = select_fields(
        body,
        &[
            "model",
            "messages",
            "temperature",
            "top_p",
            "frequency_penalty",
            "presence_penalty",
            "max_tokens",
            "stream",
            "safe_prompt",
        ],
    );
    if body["seed"].as_f64() != Some(-1.0) {
        copy_as(&mut request, "random_seed", body, "seed");
    }
    set_stop(body, &mut request);
    tool_options(body, &mut request);
    if storage::truthy(&body["json_schema"]) {
        request.insert(
            "response_format".into(),
            response_format(&body["json_schema"], true),
        );
    }
    Ok(request)
}

fn deepseek(app: &AppState, body: &mut Value) -> Result<Map<String, Value>, FetchError> {
    let mut options = Map::new();
    logprobs(body, &mut options);
    tool_options(body, &mut options);
    if let Some(Value::Array(tools)) = options.get_mut("tools") {
        for tool in tools {
            if let Some(parameters) = tool
                .pointer_mut("/function/parameters")
                .and_then(Value::as_object_mut)
                && parameters
                    .get("required")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
            {
                parameters.shift_remove("required");
            }
        }
    }
    if storage::truthy(&body["json_schema"]) {
        json_object(&mut options, body)?;
    }
    if !body["messages"].is_array() {
        return Err(FetchError::unknown("messages.forEach is not a function"));
    }
    prompt::apply(app, body, "semi_tools")?;
    if let Some(messages) = body["messages"].as_array_mut() {
        let has_tools = options.contains_key("tools")
            || messages.iter().any(|message| message["role"] == "tool");
        if !has_tools
            && let Some(last) = messages
                .last_mut()
                .filter(|message| message["role"] == "assistant")
        {
            last["prefix"] = json!(true);
        }
        for message in messages {
            if message["tool_calls"].is_array() && message.get("reasoning_content").is_none() {
                message["reasoning_content"] = json!("");
            }
        }
    }
    if storage::truthy(&body["include_reasoning"]) && storage::truthy(&body["reasoning_effort"]) {
        copy(&mut options, body, "reasoning_effort");
    }
    let mut request = select_fields(
        body,
        &[
            "messages",
            "model",
            "temperature",
            "max_tokens",
            "stream",
            "presence_penalty",
            "frequency_penalty",
            "top_p",
            "stop",
            "seed",
        ],
    );
    request.insert("thinking".into(), thinking(body));
    request.extend(options);
    Ok(request)
}

fn xai(body: &mut Value) -> Result<Map<String, Value>, FetchError> {
    prompt::xai(body)?;
    let mut request = select_fields(
        body,
        &[
            "messages",
            "model",
            "temperature",
            "max_tokens",
            "max_completion_tokens",
            "stream",
            "presence_penalty",
            "frequency_penalty",
            "top_p",
            "seed",
            "n",
        ],
    );
    logprobs(body, &mut request);
    tool_options(body, &mut request);
    set_stop(body, &mut request);
    if storage::truthy(&body["reasoning_effort"]) {
        let effort = if body["reasoning_effort"] == "high" {
            "high"
        } else {
            "low"
        };
        request.insert("reasoning_effort".into(), json!(effort));
    }
    if storage::truthy(&body["json_schema"]) {
        request.insert(
            "response_format".into(),
            response_format(&body["json_schema"], false),
        );
    }
    Ok(request)
}

async fn send(
    app: &AppState,
    url: &str,
    headers: HeaderMap,
    body: Value,
    streaming: bool,
) -> Result<Response, FetchError> {
    let reply = app
        .model_http
        .fetch(Method::POST, url, headers, Some(json_bytes(&body)))
        .await?;
    if streaming {
        return Ok(forward_stream(reply, None).await);
    }
    let status = reply.status();
    if status.is_success() {
        return Ok(send_json_value(reply.json().await.map_err(parse_failure)?));
    }
    let text = reply.text().await.map_err(parse_failure)?;
    let error: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let mut response = if error.is_null() {
        json_error(StatusCode::INTERNAL_SERVER_ERROR)
    } else {
        send_json_value(error)
    };
    *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    Ok(response)
}

fn hosted_payload(
    app: &AppState,
    body: &mut Value,
    provider: Provider,
) -> Result<Map<String, Value>, FetchError> {
    if matches!(provider, Provider::ElectronHub) {
        super::openrouter::cache_electronhub(app, body)?;
    }
    let mut request = select_fields(
        body,
        &[
            "messages",
            "model",
            "temperature",
            "max_tokens",
            "stream",
            "presence_penalty",
            "frequency_penalty",
            "top_p",
            "seed",
        ],
    );
    tool_options(body, &mut request);
    if storage::truthy(&body["json_schema"]) {
        request.insert(
            "response_format".into(),
            response_format(&body["json_schema"], true),
        );
    }
    if storage::truthy(&body["reasoning_effort"]) {
        copy(&mut request, body, "reasoning_effort");
    }
    match provider {
        Provider::Aimlapi => {
            logprobs(body, &mut request);
            set_stop(body, &mut request);
            copy(&mut request, body, "n");
        }
        Provider::Chutes => {
            logprobs(body, &mut request);
            request.extend(select_fields(
                body,
                &[
                    "top_k",
                    "logit_bias",
                    "min_p",
                    "stop",
                    "repetition_penalty",
                    "reasoning_effort",
                ],
            ));
        }
        Provider::ElectronHub => {
            request.extend(select_fields(body, &["top_k", "logit_bias"]));
            if storage::truthy(&body["enable_web_search"]) {
                request.insert("web_search".into(), json!(true));
            }
        }
        _ => unreachable!(),
    }
    Ok(request)
}

fn minimax(app: &AppState, body: &mut Value) -> Result<Map<String, Value>, FetchError> {
    prompt::apply(app, body, "merge_tools")?;
    let mut request = select_fields(
        body,
        &[
            "messages",
            "model",
            "temperature",
            "max_tokens",
            "stream",
            "top_p",
            "stop",
        ],
    );
    if body["model"] == "M2-her" {
        let max = body["max_tokens"].as_f64().map(|n| n.min(2048.));
        request.insert("max_tokens".into(), json!(max));
    }
    tool_options(body, &mut request);
    Ok(request)
}

fn ai21(app: &AppState, body: &mut Value) -> Result<Map<String, Value>, FetchError> {
    let mut request = select_fields(
        body,
        &[
            "model",
            "temperature",
            "max_tokens",
            "stream",
            "top_p",
            "tools",
            "stop",
        ],
    );
    if storage::truthy(&body["json_schema"]) {
        json_object(&mut request, body)?;
    }
    request.insert(
        "messages".into(),
        Value::Array(prompt::named_messages(app, body, false)?),
    );
    Ok(request)
}

fn cohere(app: &AppState, body: &mut Value) -> Result<Map<String, Value>, FetchError> {
    let mut request = select_fields(
        body,
        &[
            "model",
            "temperature",
            "max_tokens",
            "seed",
            "frequency_penalty",
            "presence_penalty",
        ],
    );
    request.insert(
        "messages".into(),
        Value::Array(prompt::named_messages(app, body, true)?),
    );
    request.insert("stream".into(), json!(storage::truthy(&body["stream"])));
    request.insert("documents".into(), json!([]));
    for (name, field) in [("k", "top_k"), ("p", "top_p"), ("stop_sequences", "stop")] {
        copy_as(&mut request, name, body, field);
    }
    let mut tools = match body.get_mut("tools").map(Value::take) {
        Some(Value::Array(tools)) => tools,
        _ => Vec::new(),
    };
    for tool in &mut tools {
        if let Some(params) = tool
            .pointer_mut("/function/parameters")
            .and_then(Value::as_object_mut)
            && params.get("$schema").is_some_and(storage::truthy)
        {
            params.shift_remove("$schema");
        }
    }
    request.insert("tools".into(), Value::Array(tools));
    if body["model"]
        .as_str()
        .is_some_and(|model| model.ends_with("08-2024"))
    {
        request.insert("safety_mode".into(), json!("OFF"));
    }
    if storage::truthy(&body["json_schema"]) {
        request.insert(
            "response_format".into(),
            json!({"type":"json_schema","schema":body["json_schema"]["value"]}),
        );
    }
    Ok(request)
}
