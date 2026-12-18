mod fields;

use axum::{
    Json, Router,
    body::{Body, Bytes},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use futures_util::{StreamExt, stream};
use reqwest::Method;
use serde_json::{Map, Value, json};

use crate::{
    AppState,
    accounts::Profile,
    catalog,
    model_compat::{
        AbortOnDrop, encode_uri_component, forward_stream, headers, json_bytes, json_error,
        parse_failure, provider_headers, select_fields, send_json_value, status, trim_v1, trimmed,
    },
    model_http::FetchError,
    storage,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/backends/text-completions/status", post(models))
        .route("/api/backends/text-completions/props", post(props))
        .route("/api/backends/text-completions/generate", post(generate))
        .route(
            "/api/backends/text-completions/ollama/download",
            post(ollama_download),
        )
        .route(
            "/api/backends/text-completions/ollama/caption-image",
            post(ollama_caption),
        )
        .route(
            "/api/backends/text-completions/llamacpp/props",
            post(llama_props),
        )
        .route(
            "/api/backends/text-completions/llamacpp/slots",
            post(llama_slots),
        )
        .route(
            "/api/backends/text-completions/tabby/download",
            post(tabby_download),
        )
}

fn api_type(body: &Value) -> &str {
    body["api_type"].as_str().unwrap_or_default()
}

fn api_server(body: &Value) -> Option<String> {
    let server = match api_type(body) {
        "togetherai" => "https://api.together.xyz",
        "infermaticai" => "https://api.totalgpt.ai",
        "dreamgen" => "https://dreamgen.com",
        "openrouter" => "https://openrouter.ai/api",
        "featherless" => "https://api.featherless.ai/v1",
        "mancer" => {
            let url = trimmed(&body["api_server"]);
            return crate::model_compat::https_on_domain(&url, &["mancer.tech"]).then_some(url);
        }
        _ => {
            return body
                .get("api_server")
                .filter(|url| storage::truthy(url))
                .map(trimmed);
        }
    };
    Some(server.to_owned())
}

fn models_path(provider: &str) -> &str {
    match provider {
        "generic" | "ooba" | "vllm" | "aphrodite" | "koboldcpp" | "llamacpp" | "infermaticai"
        | "openrouter" | "featherless" => "/v1/models",
        "dreamgen" => "/api/openai/v1/models",
        "mancer" => "/oai/v1/models",
        "tabby" => "/v1/model/list",
        "togetherai" => "/api/models?&info",
        "ollama" => "/api/tags",
        "huggingface" => "/info",
        _ => "",
    }
}

fn generation_path(provider: &str) -> &str {
    match provider {
        "generic" | "vllm" | "featherless" | "aphrodite" | "ooba" | "tabby" | "koboldcpp"
        | "togetherai" | "infermaticai" | "huggingface" => "/v1/completions",
        "dreamgen" => "/api/openai/v1/completions",
        "mancer" => "/oai/v1/completions",
        "llamacpp" => "/completion",
        "ollama" => "/api/generate",
        "openrouter" => "/v1/chat/completions",
        _ => "",
    }
}

async fn additional(
    app: &AppState,
    body: &Value,
    base: &str,
    content_type: &'static str,
) -> Result<HeaderMap, FetchError> {
    provider_headers(
        app,
        api_type(body),
        base,
        body["secret_id"].as_str(),
        headers(content_type),
    )
    .await
}

async fn models(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    match models_response(&app, &body).await {
        Ok(response) => response,
        Err(_) => status(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn models_response(app: &AppState, body: &Value) -> Result<Response, FetchError> {
    let Some(server) = api_server(body) else {
        return Ok(status(StatusCode::BAD_REQUEST));
    };
    let server = server.replacen("localhost", "127.0.0.1", 1);
    let base = trim_v1(&server);
    let provider = api_type(body);
    let args = additional(app, body, base, "application/json").await?;
    let path = models_path(provider);
    let reply = app
        .model_http
        .fetch(Method::GET, &format!("{base}{path}"), args.clone(), None)
        .await?;
    if !reply.status().is_success() {
        return Ok(status(StatusCode::BAD_REQUEST));
    }
    let lm_studio = reply
        .headers()
        .get("x-powered-by")
        .is_some_and(|value| value == "Express");
    let mut data: Value = reply.json().await.map_err(parse_failure)?;
    let entries = match provider {
        "togetherai" => data.as_array(),
        "ollama" => data["models"].as_array(),
        _ => None,
    };
    if let Some(entries) = entries {
        data = json!({"data": entries.iter().map(|entry| {
            let mut record = Map::new();
            if let Some(name) = entry.get("name") {
                record.insert("id".into(), name.clone());
            }
            if let Some(fields) = entry.as_object() {
                record.extend(fields.clone());
            }
            Value::Object(record)
        }).collect::<Vec<_>>()});
    }
    if provider == "huggingface" {
        data = json!({"data": []});
    }
    if data.is_null() {
        return Err(FetchError::unknown("Cannot read model data"));
    }
    let Some(list) = data.get_mut("data").and_then(Value::as_array_mut) else {
        return Ok(status(StatusCode::BAD_REQUEST));
    };
    let mut model = list
        .first()
        .and_then(|entry| entry.get("id"))
        .filter(|id| storage::truthy(id))
        .cloned()
        .unwrap_or_else(|| json!("Valid"));
    let mut response_headers = HeaderMap::new();
    let secondary = match provider {
        "ooba" if !lm_studio => Some(("/v1/internal/model/info", "model_name")),
        "tabby" => Some(("/v1/model", "id")),
        _ => None,
    };
    if let Some((path, field)) = secondary
        && let Ok(reply) = app
            .model_http
            .fetch(Method::GET, &format!("{base}{path}"), args, None)
            .await
    {
        if reply.status().is_success() {
            if let Ok(info) = reply.json::<Value>().await {
                if storage::truthy(&info[field]) {
                    model = info[field].clone();
                }
                if provider == "ooba" {
                    response_headers
                        .insert("x-supports-tokenization", HeaderValue::from_static("true"));
                }
            }
        } else if provider == "tabby" {
            model = json!("None");
        }
    }
    Ok((
        response_headers,
        Json(json!({"result": model, "data": std::mem::take(list)})),
    )
        .into_response())
}

async fn props(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or(Value::Null, |Json(body)| body);
    match model_props(&app, &body).await {
        Ok(response) => response,
        Err(_) => status(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn model_props(app: &AppState, body: &Value) -> Result<Response, FetchError> {
    let Some(server) = api_server(body) else {
        return Ok(status(StatusCode::BAD_REQUEST));
    };
    let base = trim_v1(&server);
    let mut endpoint = format!("{base}/props");
    let provider = api_type(body);
    if provider == "llamacpp" && storage::truthy(&body["model"]) {
        endpoint.push_str("?model=");
        endpoint.push_str(&encode_uri_component(&trimmed(&body["model"])));
    }
    let args = additional(app, body, base, "").await?;
    let reply = app
        .model_http
        .fetch(Method::GET, &endpoint, args, None)
        .await?;
    if !reply.status().is_success() {
        return Ok(status(StatusCode::BAD_REQUEST));
    }
    let mut props: Value = reply.json().await.map_err(parse_failure)?;
    let mut template = props["chat_template"]
        .as_str()
        .ok_or_else(|| FetchError::unknown("Invalid chat template"))?
        .to_owned();
    if provider == "llamacpp"
        && let Some(content) = template.strip_suffix('\0')
    {
        template = format!("{content}\n");
        props["chat_template"] = json!(template);
    }
    props["chat_template_hash"] = json!(storage::sha256_hex(template.as_bytes()));
    Ok(send_json_value(props))
}

fn generation_body(app: &AppState, provider: &str, mut body: Value) -> Value {
    let allowed = match provider {
        "generic" => {
            if let Some(stops) = body.get_mut("stop").and_then(Value::as_array_mut) {
                stops.truncate(4);
            }
            fields::OPENAI
        }
        "vllm" | "featherless" => fields::VLLM,
        "infermaticai" => fields::INFERMATICAI,
        "togetherai" => fields::TOGETHERAI,
        "openrouter" => {
            let providers = body["provider"]
                .as_array()
                .filter(|items| !items.is_empty());
            let mut routing = Map::new();
            if let Some(providers) = providers {
                routing.insert(
                    "allow_fallbacks".into(),
                    body.get("allow_fallbacks")
                        .filter(|fallbacks| !fallbacks.is_null())
                        .cloned()
                        .unwrap_or_else(|| json!(true)),
                );
                routing.insert("order".into(), json!(providers));
            }
            if let Some(quant) = body["quantizations"]
                .as_array()
                .filter(|items| !items.is_empty())
            {
                routing.insert("quantizations".into(), json!(quant));
            }
            if routing.is_empty() {
                if let Some(body) = body.as_object_mut() {
                    body.shift_remove("provider");
                }
            } else {
                body["provider"] = Value::Object(routing);
            }
            fields::OPENROUTER
        }
        "ollama" => {
            let batch = catalog::config_number(&app.config, "ollama.batchSize", -1.0);
            let keep_alive = catalog::config_number(&app.config, "ollama.keepAlive", -1.0);
            if batch > 0.0 {
                body["num_batch"] = json!(batch);
            }
            let mut data = select_fields(&body, &["model", "prompt", "stream"]);
            if data.get("stream").is_none_or(Value::is_null) {
                data.insert("stream".into(), Value::Bool(false));
            }
            data.insert("keep_alive".into(), json!(keep_alive));
            data.insert("raw".into(), json!(true));
            data.insert(
                "options".into(),
                Value::Object(select_fields(&body, fields::OLLAMA)),
            );
            return Value::Object(data);
        }
        _ => return body,
    };
    Value::Object(select_fields(&body, allowed))
}

async fn generate(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    match generate_response(&app, body).await {
        Ok(response) => response,
        Err(error) => Json(json!({"error": true, "status": error.code, "response": error.message}))
            .into_response(),
    }
}

async fn generate_response(app: &AppState, mut body: Value) -> Result<Response, FetchError> {
    let Some(server) = api_server(&body) else {
        return Ok(status(StatusCode::BAD_REQUEST));
    };
    let server = server.replacen("localhost", "127.0.0.1", 1);
    body["api_server"] = json!(server);
    let base = trim_v1(&server);
    let provider = api_type(&body).to_owned();
    let stream = storage::truthy(&body["stream"]);
    let args = additional(app, &body, &server, "application/json").await?;
    let path = generation_path(&provider);
    let mut abort = if provider == "koboldcpp" {
        Some(AbortOnDrop::new(
            &app.model_http,
            format!("{base}/api/extra/abort"),
            additional(app, &body, base, "").await?,
        ))
    } else {
        None
    };
    let payload = generation_body(app, &provider, body);
    let reply = app
        .model_http
        .fetch(
            Method::POST,
            &format!("{base}{path}"),
            args,
            Some(json_bytes(&payload)),
        )
        .await;
    let reply = match reply {
        Ok(reply) => reply,
        Err(error) => {
            if let Some(guard) = &mut abort {
                guard.finish();
            }
            return Err(error);
        }
    };
    if stream {
        return Ok(if provider == "ollama" {
            ollama_stream(reply)
        } else {
            forward_stream(reply, abort).await
        });
    }
    let result = async {
        if !reply.status().is_success() {
            let status = reply.status().as_u16();
            let text = reply.text().await.map_err(parse_failure)?;
            return Ok(
                Json(json!({"error": true, "status": status, "response": text})).into_response(),
            );
        }
        let mut data = reply.json::<Value>().await.map_err(parse_failure)?;
        if provider == "infermaticai" {
            if data.is_null() {
                return Err(FetchError::unknown(
                    "Cannot set properties of null (setting 'choices')",
                ));
            }
            if !data.is_object() {
                return Err(FetchError::unknown("Invalid InfermaticAI response"));
            }
            let choices = data["choices"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|choice| {
                    let mut fields = select_fields(choice, &["text", "logprobs", "index"]);
                    if storage::truthy(&choice["message"]["content"]) {
                        fields.insert("text".into(), choice["message"]["content"].clone());
                    }
                    Value::Object(fields)
                })
                .collect::<Vec<_>>();
            data["choices"] = json!(choices);
        }
        Ok(send_json_value(data))
    }
    .await;
    if let Some(guard) = &mut abort {
        guard.finish();
    }
    result
}

fn ollama_stream(upstream: reqwest::Response) -> Response {
    const DONE: &[u8] = b"data: [DONE]\n\n";
    let frames = stream::unfold(
        (Box::pin(upstream.bytes_stream()), Vec::new(), false),
        |(mut input, mut pending, mut finished)| async move {
            loop {
                if let Some(newline) = pending.iter().position(|byte| *byte == b'\n') {
                    if pending[..newline].iter().all(u8::is_ascii_whitespace) {
                        pending.drain(..=newline);
                        continue;
                    }
                    if let Ok(frame) = serde_json::from_slice::<Value>(&pending[..newline]) {
                        pending.drain(..=newline);
                        return Some((
                            Ok::<_, reqwest::Error>(ollama_frame(&frame)),
                            (input, pending, finished),
                        ));
                    }
                    // A JSON object may have been split across lines.
                    if let Ok(frame) = serde_json::from_slice::<Value>(&pending) {
                        pending.clear();
                        return Some((Ok(ollama_frame(&frame)), (input, pending, finished)));
                    }
                } else if !pending.is_empty()
                    && let Ok(frame) = serde_json::from_slice::<Value>(&pending)
                {
                    pending.clear();
                    return Some((Ok(ollama_frame(&frame)), (input, pending, finished)));
                }
                if finished {
                    return None;
                }
                match input.next().await {
                    Some(Ok(chunk)) => pending.extend_from_slice(&chunk),
                    Some(Err(error)) => return Some((Err(error), (input, Vec::new(), true))),
                    None => {
                        finished = true;
                        pending.clear();
                        return Some((Ok(Bytes::from_static(DONE)), (input, pending, finished)));
                    }
                }
            }
        },
    );
    Body::from_stream(frames).into_response()
}

fn ollama_frame(data: &Value) -> Bytes {
    let string_or_empty = |key: &str| {
        data.get(key)
            .filter(|value| storage::truthy(value))
            .cloned()
            .unwrap_or_else(|| json!(""))
    };
    let payload = json!({"choices": [{"text": string_or_empty("response"), "thinking": string_or_empty("thinking")}]});
    Bytes::from(format!("data: {payload}\n\n"))
}

async fn ollama_download(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or(Value::Null, |Json(body)| body);
    if !storage::truthy(&body["name"]) || !storage::truthy(&body["api_server"]) {
        return status(StatusCode::BAD_REQUEST);
    }
    let server = trimmed(&body["api_server"]);
    let base = server.strip_suffix('/').unwrap_or(&server);
    let payload = json!({"name": body["name"], "stream": false});
    match tool_request(
        &app,
        Method::POST,
        &format!("{base}/api/pull"),
        Some(payload),
    )
    .await
    {
        Ok(reply) if reply.status().is_success() => match reply.json::<Value>().await {
            Ok(_) => Json(json!({"ok": true})).into_response(),
            Err(_) => status(StatusCode::INTERNAL_SERVER_ERROR),
        },
        Ok(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR),
        Err(_) => status(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn ollama_caption(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or(Value::Null, |Json(body)| body);
    if !storage::truthy(&body["server_url"]) || !storage::truthy(&body["model"]) {
        return status(StatusCode::BAD_REQUEST);
    }
    let server = trimmed(&body["server_url"]);
    let mut payload = select_fields(&body, &["model", "prompt"]);
    payload.insert("images".into(), json!([body["image"]]));
    payload.insert("stream".into(), json!(false));
    match tool_request(
        &app,
        Method::POST,
        &format!("{}/api/generate", trim_v1(&server)),
        Some(Value::Object(payload)),
    )
    .await
    {
        Ok(reply) if reply.status().is_success() => match reply.json::<Value>().await {
            Ok(data) if storage::truthy(&data["response"]) => {
                Json(json!({"caption": data["response"]})).into_response()
            }
            Ok(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR),
            Err(_) => status(StatusCode::INTERNAL_SERVER_ERROR),
        },
        Ok(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR),
        Err(_) => status(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn llama_props(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or(Value::Null, |Json(body)| body);
    if !storage::truthy(&body["server_url"]) {
        return status(StatusCode::BAD_REQUEST);
    }
    let server = trimmed(&body["server_url"]);
    llama_tool_response(
        tool_request(
            &app,
            Method::GET,
            &format!("{}/props", trim_v1(&server)),
            None,
        )
        .await,
    )
    .await
}

async fn llama_slots(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or(Value::Null, |Json(body)| body);
    let Some(action) = body["action"]
        .as_str()
        .filter(|action| matches!(*action, "erase" | "info" | "restore" | "save"))
    else {
        return status(StatusCode::BAD_REQUEST);
    };
    if !storage::truthy(&body["server_url"]) {
        return status(StatusCode::BAD_REQUEST);
    }
    let server = trimmed(&body["server_url"]);
    let base = trim_v1(&server);
    if action == "info" {
        return llama_tool_response(
            tool_request(&app, Method::GET, &format!("{base}/slots"), None).await,
        )
        .await;
    }
    let slot = trimmed(&body["id_slot"]);
    if slot.is_empty()
        || !slot.bytes().all(|ch| ch.is_ascii_digit())
        || (action != "erase" && !storage::truthy(&body["filename"]))
    {
        return status(StatusCode::BAD_REQUEST);
    }
    let payload = if action == "erase" {
        json!({})
    } else {
        json!({"filename": trimmed(&body["filename"])})
    };
    let url = format!("{base}/slots/{slot}?action={action}");
    llama_tool_response(tool_request(&app, Method::POST, &url, Some(payload)).await).await
}

async fn llama_tool_response(reply: Result<reqwest::Response, FetchError>) -> Response {
    match reply {
        Ok(reply) if reply.status().is_success() => reply.json::<Value>().await.map_or_else(
            |_| status(StatusCode::INTERNAL_SERVER_ERROR),
            send_json_value,
        ),
        Ok(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR),
        Err(_) => status(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn tabby_download(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    tabby_download_response(&app, &body)
        .await
        .unwrap_or_else(|_| status(StatusCode::INTERNAL_SERVER_ERROR))
}

async fn tabby_download_response(app: &AppState, body: &Value) -> Result<Response, FetchError> {
    let Some(server) = api_server(body) else {
        return Ok(status(StatusCode::BAD_REQUEST));
    };
    let base = server.strip_suffix('/').unwrap_or(&server);
    let args = additional(app, body, base, "application/json").await?;
    let permission = app
        .model_http
        .fetch(
            Method::GET,
            &format!("{base}/v1/auth/permission"),
            args.clone(),
            None,
        )
        .await?;
    if !permission.status().is_success() {
        return Ok(json_error(StatusCode::INTERNAL_SERVER_ERROR));
    }
    let permission: Value = permission.json().await.map_err(parse_failure)?;
    if permission["permission"] != "admin" {
        return Ok(json_error(StatusCode::FORBIDDEN));
    }
    let reply = app
        .model_http
        .fetch(
            Method::POST,
            &format!("{base}/v1/download"),
            args,
            Some(json_bytes(body)),
        )
        .await?;
    if !reply.status().is_success() {
        return Ok(json_error(StatusCode::INTERNAL_SERVER_ERROR));
    }
    Ok(Json(json!({"ok": true})).into_response())
}

async fn tool_request(
    app: &AppState,
    method: Method,
    url: &str,
    payload: Option<Value>,
) -> Result<reqwest::Response, FetchError> {
    let content_type = if payload.is_some() {
        "application/json"
    } else {
        ""
    };
    app.model_http
        .fetch(
            method,
            url,
            headers(content_type),
            payload.as_ref().map(json_bytes),
        )
        .await
}
