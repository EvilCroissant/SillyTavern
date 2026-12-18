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
}

impl Provider {
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "mistralai" => Some(Self::Mistral),
            "deepseek" => Some(Self::DeepSeek),
            "xai" => Some(Self::Xai),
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
        };
        let via_proxy = storage::truthy(&body["reverse_proxy"]);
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
            }?;
            send(
                app,
                &format!("{url}/chat/completions"),
                headers,
                payload,
                streaming,
            )
            .await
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
    body: Map<String, Value>,
    streaming: bool,
) -> Result<Response, FetchError> {
    let reply = app
        .model_http
        .fetch(
            Method::POST,
            url,
            headers,
            Some(json_bytes(&Value::Object(body))),
        )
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
