mod additional;
mod azure;
mod caption;
mod claude;
pub(crate) mod custom;
pub(crate) mod gemini;
mod hosted;
mod openrouter;
mod prompt;
mod providers;

use std::sync::LazyLock;

use axum::{
    Json, Router,
    extract::Query,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use regex::Regex;
use serde_json::{Map, Value, json};
use url::Url;

use crate::{
    AppState,
    accounts::Profile,
    catalog,
    generation::TEXT_COMPLETION_MODELS,
    model_compat::{
        forward_stream_with_error, headers, json_bytes, json_error, parse_failure, select_fields,
        send_json_value, status, upstream_status_text,
    },
    model_http::FetchError,
    storage,
    tokenizers::{ModelQuery, bias_tokens},
};
use custom::{ManagedAuth, bearer, secret};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/backends/chat-completions/status", post(models))
        .route("/api/backends/chat-completions/generate", post(generate))
        .route("/api/backends/chat-completions/process", post(process))
        .route("/api/backends/chat-completions/bias", post(bias))
        .route("/api/openai/caption-image", post(caption::caption))
        .route("/api/anthropic/caption-image", post(claude::caption))
        .route("/api/google/caption-image", post(gemini::caption))
        .merge(gemini::media_routes())
}

fn source(body: &Value) -> &str {
    body["chat_completion_source"].as_str().unwrap_or_default()
}

struct Connection {
    base: String,
    headers: HeaderMap,
}

enum ConnectionError {
    Missing,
    Fetch(FetchError),
}

impl From<FetchError> for ConnectionError {
    fn from(error: FetchError) -> Self {
        Self::Fetch(error)
    }
}

fn api_root(app: &AppState, kind: &str, body: &Value, generate: bool) -> Option<&'static str> {
    Some(match kind {
        "openai" => "https://api.openai.com/v1",
        "openrouter" => "https://openrouter.ai/api/v1",
        "custom" | "workers_ai" => "",
        "mistralai" if !generate => "https://api.mistral.ai/v1",
        "cohere" if !generate => "https://api.cohere.ai/v1",
        "chutes" if !generate => "https://llm.chutes.ai/v1",
        "electronhub" if !generate => "https://api.electronhub.ai/v1",
        "deepseek" if !generate => "https://api.deepseek.com",
        "xai" if !generate => "https://api.x.ai/v1",
        "aimlapi" if !generate => "https://api.aimlapi.com/v1",
        "perplexity" if generate => "https://api.perplexity.ai",
        "groq" => "https://api.groq.com/openai/v1",
        "fireworks" if generate => "https://api.fireworks.ai/inference/v1",
        "nanogpt" => crate::model_compat::nanogpt_api(app),
        "moonshot" => "https://api.moonshot.ai/v1",
        "pollinations" if !generate => "https://gen.pollinations.ai/text",
        "pollinations" if body["pollinations_endpoint"] == "anonymous" => {
            "https://text.pollinations.ai/v1"
        }
        "pollinations" => "https://gen.pollinations.ai/v1",
        "zai" if generate && body["zai_endpoint"] == "coding" => {
            "https://api.z.ai/api/coding/paas/v4"
        }
        "zai" if generate => "https://api.z.ai/api/paas/v4",
        "siliconflow" if body["siliconflow_endpoint"] == "cn" => "https://api.siliconflow.cn/v1",
        "siliconflow" => "https://api.siliconflow.com/v1",
        _ => return None,
    })
}

async fn connection(
    app: &AppState,
    body: &Value,
    managed: Option<&ManagedAuth>,
    generate: bool,
) -> Result<Connection, ConnectionError> {
    let kind = source(body);
    if kind == "cometapi" {
        return Err(FetchError::unknown("This provider is temporarily disabled.").into());
    }
    let root = api_root(app, kind, body, generate).ok_or(ConnectionError::Missing)?;
    let reverse_proxy = storage::truthy(&body["reverse_proxy"]);
    let supports_proxy = matches!(
        kind,
        "openai" | "mistralai" | "deepseek" | "xai" | "moonshot" | "zai"
    );
    let key = if kind == "custom" && managed.is_some() {
        String::new()
    } else if supports_proxy && reverse_proxy {
        storage::string_coercion(body.get("proxy_password"))
    } else if kind == "pollinations" && body["pollinations_endpoint"] == "anonymous" {
        "anonymous".to_owned()
    } else {
        secret(app, &format!("api_key_{kind}"), body["secret_id"].as_str())
            .await?
            .unwrap_or_default()
    };
    if key.is_empty() && !reverse_proxy && kind != "custom" {
        return Err(ConnectionError::Missing);
    }
    let endpoint = if kind == "custom" {
        managed.map_or_else(
            || storage::string_coercion(body.get("custom_url")),
            |auth| auth.endpoint.clone(),
        )
    } else if kind == "workers_ai" {
        format!(
            "{}/v1",
            hosted::workers_root(body).ok_or(ConnectionError::Missing)?
        )
    } else if kind == "nanogpt" {
        format!("{root}/v1")
    } else if supports_proxy {
        let url = if reverse_proxy {
            storage::string_coercion(body.get("reverse_proxy"))
        } else {
            root.to_owned()
        };
        Url::parse(&url)
            .map_err(|_| FetchError::unknown("Invalid URL"))?
            .to_string()
    } else {
        root.to_owned()
    };
    let mut headers = headers(if generate { "application/json" } else { "" });
    match managed {
        Some(auth) => auth.insert(&mut headers)?,
        None => bearer(&mut headers, &key)?,
    }
    if matches!(kind, "openrouter" | "aimlapi") {
        add_referrer(&mut headers);
    }
    if kind == "custom" {
        custom::merge_headers(&mut headers, &body["custom_include_headers"])?;
        crate::model_compat::client_name_headers(&mut headers);
    }
    if kind == "zai" {
        headers.insert(
            header::ACCEPT_LANGUAGE,
            HeaderValue::from_static("en-US,en"),
        );
    }
    Ok(Connection {
        base: endpoint,
        headers,
    })
}

fn add_referrer(headers: &mut HeaderMap) {
    headers.insert(
        "http-referer",
        HeaderValue::from_static("https://sillytavern.app"),
    );
    headers.insert("x-title", HeaderValue::from_static("SillyTavern"));
}

async fn models(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    if matches!(source(&body), "workers_ai" | "fireworks") {
        return hosted::models(&app, &body).await;
    }
    if source(&body) == "azure_openai" {
        return azure::models(&app, &body).await;
    }
    if source(&body) == "makersuite" {
        return gemini::models(&app, &body).await;
    }
    let managed = match resolve_custom(&app, &body).await {
        Ok(managed) => managed,
        Err(error) => return error.into_response(),
    };
    let connection = match connection(&app, &body, managed.as_ref(), false).await {
        Ok(connection) => connection,
        Err(ConnectionError::Missing) => return json_error(StatusCode::BAD_REQUEST),
        Err(ConnectionError::Fetch(_)) => return json_error(StatusCode::OK),
    };
    let mut url = format!("{}/models", connection.base.trim_end_matches('/'));
    match source(&body) {
        "nanogpt" => url += "?detailed=true",
        "siliconflow" => url += "?type=text&sub_type=chat",
        _ => {}
    }
    let response = app
        .model_http
        .fetch_with_redirect(
            Method::GET,
            &url,
            connection.headers,
            None,
            managed.as_ref().is_none_or(|auth| !auth.has_key()),
        )
        .await;
    match response {
        Ok(reply) if reply.status().is_success() => match reply.json::<Value>().await {
            Ok(value) => send_json_value(models_payload(source(&body), value)),
            Err(_) => json_error(StatusCode::OK),
        },
        Ok(_) => Json(json!({"error": true, "data": {"data": []}})).into_response(),
        Err(_) => json_error(StatusCode::OK),
    }
}

fn models_payload(kind: &str, mut body: Value) -> Value {
    if kind == "pollinations"
        && let Value::Array(models) = body
    {
        return json!({"data": models.into_iter().map(|model| {
            let mut entry = Map::new();
            copy_as(&mut entry, "id", &model, "name");
            if let Value::Object(model) = model {
                entry.extend(model);
            }
            Value::Object(entry)
        }).collect::<Vec<_>>()});
    }
    if kind == "chutes"
        && let Some(models) = body.get_mut("data").and_then(Value::as_array_mut)
    {
        models.retain(|model| storage::truthy(&model["id"]));
        for model in models {
            if let Some(pricing) = model.get_mut("pricing").and_then(Value::as_object_mut)
                && pricing.contains_key("prompt")
                && pricing.contains_key("completion")
            {
                pricing.insert("input".into(), pricing["prompt"].clone());
                pricing.insert("output".into(), pricing["completion"].clone());
            }
        }
    }
    body
}

async fn resolve_custom(
    app: &AppState,
    body: &Value,
) -> Result<Option<ManagedAuth>, custom::AuthError> {
    if source(body) == "custom" {
        custom::resolve(app, body, &body["custom_url"]).await
    } else {
        Ok(None)
    }
}

async fn generate(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    let managed = match resolve_custom(&app, &body).await {
        Ok(managed) => managed,
        Err(error) => return error.into_response(),
    };
    match generate_response(&app, body, managed.as_ref()).await {
        Ok(response) => response,
        Err(ConnectionError::Missing) => json_error(StatusCode::BAD_REQUEST),
        Err(ConnectionError::Fetch(error)) => {
            let mut message = redact(managed.as_ref(), error.message);
            if error.code == "ECONNREFUSED" {
                message = format!("Connection refused: {message}");
            }
            let mut detail = json!({"message": message});
            if error.code != "UNKNOWN" {
                detail["code"] = json!(error.code);
                if managed.as_ref().is_none_or(|auth| !auth.has_key()) {
                    detail["type"] = json!("system");
                    detail["errno"] = json!(error.code);
                    detail["erroredSysCall"] = json!("connect");
                }
            }
            (StatusCode::BAD_GATEWAY, Json(json!({"error": detail}))).into_response()
        }
    }
}

fn redact(auth: Option<&ManagedAuth>, text: String) -> String {
    match auth {
        Some(auth) => auth.redact(text),
        None => text,
    }
}

async fn generate_response(
    app: &AppState,
    mut body: Value,
    managed: Option<&ManagedAuth>,
) -> Result<Response, ConnectionError> {
    let processing = body["custom_prompt_post_processing"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    if body["messages"].is_array() {
        prompt::apply(app, &mut body, &processing)?;
    }
    let google = matches!(source(&body), "makersuite" | "vertexai");
    if let Some(schema) = body.get_mut("json_schema") {
        if google {
            prompt::flatten_google_schema(schema)?;
        } else {
            prompt::flatten_schema(schema)?;
        }
    }
    if google {
        return gemini::generate(app, body).await;
    }
    let kind = source(&body);
    if let Some(provider) = providers::Provider::named(kind) {
        return provider.generate(app, body).await;
    }
    if kind == "azure_openai" {
        return azure::generate(app, &body).await;
    }
    if kind == "claude" {
        return claude::generate(app, body).await;
    }
    let kind = kind.to_owned();
    let mut connection = connection(app, &body, managed, true).await?;
    let model = body["model"].as_str().unwrap_or_default();
    let is_text = TEXT_COMPLETION_MODELS.contains(&model) || body["messages"].is_string();
    let streaming = storage::truthy(&body["stream"]);
    let mut params =
        body_parameters(app, &mut body, &kind, is_text, &mut connection.headers).await?;
    if body["stop"]
        .as_array()
        .is_some_and(|stops| !stops.is_empty())
    {
        copy(&mut params, &body, "stop");
    }
    if !is_text
        && body["tools"]
            .as_array()
            .is_some_and(|tools| !tools.is_empty())
    {
        copy(&mut params, &body, "tools");
        overwrite(&mut params, &body, "tool_choice");
    }
    if storage::truthy(&body["json_schema"])
        && !params.get("response_format").is_some_and(storage::truthy)
    {
        params.insert(
            "response_format".into(),
            response_format(&body["json_schema"], false),
        );
    }
    let mut request = select_fields(
        &body,
        &[
            "model",
            "temperature",
            "max_tokens",
            "max_completion_tokens",
            "stream",
            "presence_penalty",
            "frequency_penalty",
            "top_p",
            "top_k",
            "logit_bias",
            "seed",
            "n",
        ],
    );
    let path = if is_text {
        request.insert("prompt".into(), json!(prompt::as_text(&body["messages"])?));
        if kind == "openrouter" {
            "/chat/completions"
        } else {
            "/completions"
        }
    } else {
        copy(&mut request, &body, "messages");
        copy(&mut request, &body, "stop");
        "/chat/completions"
    };
    request.extend(params);
    let mut request = Value::Object(request);
    additional::apply(&body, &mut request, &mut connection.headers)?;
    let reply = app
        .model_http
        .fetch_with_redirect(
            Method::POST,
            &format!("{}{path}", connection.base),
            connection.headers,
            Some(json_bytes(&request)),
            managed.is_none_or(|auth| !auth.has_key()),
        )
        .await?;
    if streaming {
        return Ok(forward_stream_with_error(reply, None, |text| redact(managed, text)).await);
    }
    if reply.status().is_success() {
        let value: Value = reply.json().await.map_err(parse_failure)?;
        return Ok(send_json_value(value));
    }
    let status = reply.status();
    let status_text = upstream_status_text(&reply);
    let response = reply.text().await.map_err(parse_failure)?;
    let quota = status == StatusCode::TOO_MANY_REQUESTS
        && serde_json::from_str::<Value>(&response)
            .is_ok_and(|error| error["error"]["type"] == "insufficient_quota");
    let message = if status_text.is_empty() {
        "Unknown error occurred"
    } else {
        status_text.as_ref()
    };
    Ok(Json(json!({"error": {"message": message}, "quota_error": quota})).into_response())
}

fn copy(target: &mut Map<String, Value>, source: &Value, key: &str) {
    copy_as(target, key, source, key);
}

fn copy_as(target: &mut Map<String, Value>, key: &str, source: &Value, field: &str) {
    if let Some(value) = source.get(field) {
        target.insert(key.to_owned(), value.clone());
    }
}

fn overwrite(target: &mut Map<String, Value>, source: &Value, field: &str) {
    if let Some(value) = source.get(field) {
        target.insert(field.to_owned(), value.clone());
    } else {
        target.shift_remove(field);
    }
}

fn response_format(schema: &Value, include_desc: bool) -> Value {
    let mut info = Map::new();
    copy(&mut info, schema, "name");
    if include_desc {
        copy(&mut info, schema, "description");
    }
    info.insert(
        "strict".into(),
        schema
            .get("strict")
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or_else(|| json!(true)),
    );
    copy_as(&mut info, "schema", schema, "value");
    json!({"type": "json_schema", "json_schema": info})
}

fn schema_only(schema: &Value) -> Value {
    let mut content = Map::new();
    copy_as(&mut content, "schema", schema, "value");
    json!({"type": "json_schema", "json_schema": content})
}

fn json_object(params: &mut Map<String, Value>, body: &mut Value) -> Result<(), FetchError> {
    use serde::Serialize;
    let mut encoded = Vec::new();
    let schema = if let Some(schema) = body["json_schema"].get("value") {
        let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
        schema
            .serialize(&mut serde_json::Serializer::with_formatter(
                &mut encoded,
                formatter,
            ))
            .map_err(|error| FetchError::unknown(error.to_string()))?;
        String::from_utf8_lossy(&encoded)
    } else {
        "undefined".into()
    };
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return Err(FetchError::unknown("messages.push is not a function"));
    };
    messages.push(
        json!({"role": "user", "content": format!("JSON schema for the response:\n{schema}")}),
    );
    params.insert("response_format".into(), json!({"type": "json_object"}));
    Ok(())
}

fn thinking(body: &Value) -> Value {
    json!({"type": if storage::truthy(&body["include_reasoning"]) { "enabled" } else { "disabled" }})
}

fn positive(value: &Value) -> bool {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .is_some_and(|value| value > 0.0)
        || value.as_bool() == Some(true)
}

async fn body_parameters(
    app: &AppState,
    body: &mut Value,
    kind: &str,
    is_text: bool,
    headers: &mut HeaderMap,
) -> Result<Map<String, Value>, FetchError> {
    let mut params = Map::new();
    let schema = storage::truthy(&body["json_schema"]);
    match kind {
        "openai" | "custom" => {
            if !is_text && positive(&body["logprobs"]) {
                params.insert("logprobs".into(), json!(true));
                copy_as(&mut params, "top_logprobs", body, "logprobs");
            } else {
                copy(&mut params, body, "logprobs");
            }
            if kind == "custom" {
                if schema {
                    params.insert(
                        "response_format".into(),
                        response_format(&body["json_schema"], false),
                    );
                }
            } else if catalog::config_bool(&app.config, "openai.randomizeUserId", false) {
                params.insert("user".into(), json!(uuid::Uuid::new_v4().to_string()));
            }
            if let Some(messages) = body.get_mut("messages") {
                prompt::embed_audio(messages);
            }
            add_reasoning(&mut params, body, kind);
        }
        "openrouter" => openrouter::parameters(app, body, &mut params).await?,
        "workers_ai" => {
            copy(&mut params, body, "repetition_penalty");
            if schema {
                params.insert(
                    "response_format".into(),
                    json!({"type":"json_schema", "json_schema": body["json_schema"]["value"]}),
                );
            }
        }
        "perplexity" => {
            copy(&mut params, body, "reasoning_effort");
            prompt::apply(app, body, "strict")?;
            if schema {
                params.insert("response_format".into(), schema_only(&body["json_schema"]));
            }
        }
        "groq" | "fireworks" => {
            if schema {
                params.insert(
                    "response_format".into(),
                    response_format(&body["json_schema"], true),
                );
            }
            if kind == "fireworks" {
                if storage::truthy(&body["reasoning_effort"]) {
                    copy(&mut params, body, "reasoning_effort");
                }
                if let Some(chat) = body["chat_id"].as_str().filter(|chat| !chat.is_empty()) {
                    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &app.cookie_secret);
                    let mac = ring::hmac::sign(&key, chat.as_bytes());
                    let value: String = mac.as_ref()[..8]
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect();
                    headers.insert(
                        "x-session-affinity",
                        HeaderValue::from_str(&value).expect("hex header"),
                    );
                }
            }
        }
        "nanogpt" => openrouter::nano_parameters(app, body, &mut params, headers)?,
        "pollinations" => {
            let seed = body
                .get("seed")
                .filter(|value| !value.is_null())
                .cloned()
                .unwrap_or_else(|| json!((uuid::Uuid::new_v4().as_u128() % 99_999_999) as u64));
            params.insert("seed".into(), seed);
            if body["pollinations_endpoint"] != "anonymous" {
                copy(&mut params, body, "reasoning_effort");
                if schema {
                    params.insert("response_format".into(), schema_only(&body["json_schema"]));
                }
            }
        }
        "moonshot" | "zai" | "siliconflow" => {
            if kind != "siliconflow" {
                params.insert("thinking".into(), thinking(body));
            }
            if schema {
                json_object(&mut params, body)?;
            } else if kind == "moonshot"
                && let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut)
                && !messages.iter().any(|message| message["role"] == "tool")
                && let Some(last) = messages
                    .last_mut()
                    .filter(|message| message["role"] == "assistant")
            {
                last["partial"] = json!(true);
            }
        }
        _ => {}
    }
    Ok(params)
}

const REASONING_MODELS: &[&str] = &[
    "o1",
    "o3-mini",
    "o3-mini-2025-01-31",
    "o4-mini",
    "o4-mini-2025-04-16",
    "o3",
    "o3-2025-04-16",
    "gpt-5",
    "gpt-5-2025-08-07",
    "gpt-5-mini",
    "gpt-5-mini-2025-08-07",
    "gpt-5-nano",
    "gpt-5-nano-2025-08-07",
    "gpt-5.1",
    "gpt-5.1-2025-11-13",
    "gpt-5.1-chat-latest",
    "gpt-5.2",
    "gpt-5.2-2025-12-11",
    "gpt-5.2-chat-latest",
    "gpt-5.3-chat-latest",
    "gpt-5.4",
    "gpt-5.4-2026-03-05",
    "gpt-5.4-mini",
    "gpt-5.4-mini-2026-03-17",
    "gpt-5.4-nano",
    "gpt-5.4-nano-2026-03-17",
    "gpt-5.5",
    "gpt-5.5-2026-04-23",
    "gpt-5.6",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-6-astra",
    "gpt-6.1-sol",
    "gpt-6.1-terra",
    "gpt-6-sol",
    "gpt-6-luna",
];

fn add_reasoning(params: &mut Map<String, Value>, body: &Value, kind: &str) {
    static VERBOSITY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:gpt-5|gpt-6(?:\.[0-9]+)?-)").expect("model name pattern")
    });
    let model = body["model"].as_str().unwrap_or_default();
    let effort = &body["reasoning_effort"];
    if storage::truthy(effort) {
        if let Some(effort) = openai_reasoning_effort(body) {
            params.insert("reasoning_effort".into(), effort);
        } else if kind == "custom"
            && model
                .strip_prefix("koboldcpp/")
                .is_some_and(|model| !model.is_empty())
        {
            copy(params, body, "reasoning_effort");
        }
    }
    if storage::truthy(&body["verbosity"]) && VERBOSITY.is_match(model) {
        copy(params, body, "verbosity");
    }
}

fn openai_reasoning_effort(body: &Value) -> Option<Value> {
    let model = body["model"].as_str().unwrap_or_default();
    if !REASONING_MODELS.contains(&model) {
        return None;
    }
    if model == "gpt-5.3-chat-latest" {
        return Some(json!("medium"));
    }
    body.get("reasoning_effort").map(|effort| {
        if effort == "min" {
            json!("minimal")
        } else {
            effort.clone()
        }
    })
}

async fn process(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let mut body = body.map_or(Value::Null, |Json(body)| body);
    if !body["messages"].is_array() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Invalid messages format"})),
        )
            .into_response();
    }
    let Some(kind) = body["type"]
        .as_str()
        .filter(|kind| prompt::PROCESSING_TYPES.contains(kind))
        .map(str::to_owned)
    else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "Unknown processing type"})),
        )
            .into_response();
    };
    let result = storage::blocking(move || {
        prompt::apply(&app, &mut body, &kind)
            .map_err(|error| crate::ApiError::internal(error.message))?;
        Ok(Json(json!({"messages": body["messages"].take()})))
    })
    .await;
    result.map_or_else(
        |_| status(StatusCode::INTERNAL_SERVER_ERROR),
        IntoResponse::into_response,
    )
}

async fn bias(
    Profile(app): Profile,
    Query(query): Query<ModelQuery>,
    body: Option<Json<Value>>,
) -> Response {
    let Some(Json(Value::Array(body))) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    Json(bias_tokens(&app, &query.model, &body).await).into_response()
}
