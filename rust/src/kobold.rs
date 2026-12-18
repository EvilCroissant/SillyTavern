use std::cmp::Ordering;

use axum::{
    Json, Router,
    extract::{Multipart, multipart::MultipartRejection},
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Method, Url};
use serde_json::{Map, Value, json};

use crate::{
    AppState,
    accounts::Profile,
    model_compat::{
        AbortOnDrop, apply_request_overrides, forward_stream, headers, json_bytes, json_error,
        parse_failure, provider_headers, select_fields, send_json_value, status,
    },
    model_http::FetchError,
    storage,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/backends/kobold/status", post(models))
        .route("/api/backends/kobold/generate", post(generate))
        .route("/api/backends/kobold/transcribe-audio", post(transcribe))
        .route("/api/backends/kobold/embed", post(embed))
}

fn api_server(body: &Value) -> Option<String> {
    Some(
        body["api_server"]
            .as_str()?
            .replacen("localhost", "127.0.0.1", 1),
    )
}

async fn get_json(app: &AppState, url: &str) -> Option<Value> {
    let reply = app
        .model_http
        .fetch(Method::GET, url, headers(""), None)
        .await
        .ok()?;
    if reply.status().is_success() {
        reply.json().await.ok()
    } else {
        None
    }
}

async fn models(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let Some(base) = api_server(&body) else {
        return status(StatusCode::BAD_REQUEST);
    };
    let united = format!("{base}/v1/info/version");
    let cpp = format!("{base}/extra/version");
    let current = format!("{base}/v1/model");
    let (united, cpp, current) = tokio::join!(
        get_json(&app, &united),
        get_json(&app, &cpp),
        get_json(&app, &current),
    );
    let mut entries = Map::new();
    let united = united.unwrap_or_else(|| json!({"result": "0.0.0"}));
    if let Some(result) = united.get("result") {
        entries.insert("koboldUnitedVersion".into(), result.clone());
    }
    if let Some(result) = cpp.as_ref().and_then(|cpp| cpp.get("result")) {
        entries.insert("koboldCppVersion".into(), result.clone());
    }
    match current.filter(storage::truthy) {
        None => {
            entries.insert("model".into(), json!("no_connection"));
        }
        Some(result) if result["result"] == "ReadOnly" => {
            entries.insert("model".into(), json!("no_connection"));
        }
        Some(result) => {
            if let Some(model) = result.get("result") {
                entries.insert("model".into(), model.clone());
            }
        }
    }
    Json(entries).into_response()
}

fn settings(body: &Value) -> Value {
    let mut output = select_fields(body, &["prompt", "max_context_length", "max_length"]);
    for flag in [
        "use_story",
        "use_memory",
        "use_authors_note",
        "use_world_info",
    ] {
        output.insert(flag.into(), json!(false));
    }
    if !storage::truthy(&body["gui_settings"]) {
        output.extend(select_fields(
            body,
            &[
                "rep_pen",
                "rep_pen_range",
                "rep_pen_slope",
                "temperature",
                "tfs",
                "top_a",
                "top_k",
                "top_p",
                "min_p",
                "typical",
                "sampler_order",
                "use_default_badwordsids",
                "mirostat",
                "mirostat_eta",
                "mirostat_tau",
                "grammar",
                "sampler_seed",
            ],
        ));
        output.insert(
            "singleline".into(),
            json!(storage::truthy(&body["singleline"])),
        );
        if storage::truthy(&body["stop_sequence"]) {
            output.insert("stop_sequence".into(), body["stop_sequence"].clone());
        }
    }
    Value::Object(output)
}

async fn generate(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let Some(base) = api_server(&body) else {
        return status(StatusCode::BAD_REQUEST);
    };
    generate_request(&app, &base, &body)
        .await
        .unwrap_or_else(|_| json_error(StatusCode::OK))
}

async fn generate_request(
    app: &AppState,
    base: &str,
    body: &Value,
) -> Result<Response, FetchError> {
    let mut args = headers("application/json");
    apply_request_overrides(app, base, &mut args)?;
    let mut abort = storage::truthy(&body["can_abort"])
        .then(|| AbortOnDrop::new(&app.model_http, format!("{base}/extra/abort"), headers("")));
    let streaming = storage::truthy(&body["streaming"]);
    let path = if streaming {
        "/extra/generate/stream"
    } else {
        "/v1/generate"
    };
    let reply = app
        .model_http
        .fetch(
            Method::POST,
            &format!("{base}{path}"),
            args,
            Some(json_bytes(&settings(body))),
        )
        .await;
    if streaming && let Ok(reply) = reply {
        return Ok(forward_stream(reply, abort).await);
    }
    let result = async {
        let reply = reply?;
        if reply.status().is_success() {
            return reply
                .json::<Value>()
                .await
                .map(send_json_value)
                .map_err(parse_failure);
        }
        let error = reply.text().await.map_err(parse_failure)?;
        let detail = serde_json::from_str::<Value>(&error)
            .ok()
            .and_then(|body| body.get("detail")?.get("msg").cloned())
            .filter(storage::truthy)
            .unwrap_or_else(|| json!(error));
        Ok((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": detail}})),
        )
            .into_response())
    }
    .await;
    if let Some(guard) = &mut abort {
        guard.finish();
    }
    result
}

async fn transcribe(
    Profile(app): Profile,
    parts: Result<Multipart, MultipartRejection>,
) -> Response {
    let Ok(mut parts) = parts else {
        return status(StatusCode::BAD_REQUEST);
    };
    let mut server = None;
    let mut audio = None;
    loop {
        match parts.next_field().await {
            Ok(Some(field)) => match field.name() {
                Some("server") if field.file_name().is_none() => {
                    let Ok(value) = field.text().await else {
                        return status(StatusCode::BAD_REQUEST);
                    };
                    server = Some(value);
                }
                Some("avatar") if field.file_name().is_some() => {
                    let Ok(value) = field.bytes().await else {
                        return status(StatusCode::BAD_REQUEST);
                    };
                    audio = Some(value);
                }
                _ => {}
            },
            Ok(None) => break,
            Err(_) => return status(StatusCode::BAD_REQUEST),
        }
    }
    let (Some(server), Some(audio)) = (server.filter(|value| !value.is_empty()), audio) else {
        return status(StatusCode::BAD_REQUEST);
    };
    let payload = json!({"prompt": "", "audio_data": STANDARD.encode(audio)});
    match request_tool(&app, &server, "/api/extra/transcribe", &payload).await {
        Ok(reply) if reply.status().is_success() => reply
            .json::<Value>()
            .await
            .map_or_else(|_| internal(), |reply| Json(reply).into_response()),
        Ok(reply) => reply.text().await.map_or_else(
            |_| internal(),
            |text| (StatusCode::INTERNAL_SERVER_ERROR, Html(text)).into_response(),
        ),
        Err(_) => internal(),
    }
}

async fn embed(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or(Value::Null, |Json(body)| body);
    if !storage::truthy(&body["server"]) {
        return status(StatusCode::BAD_REQUEST);
    }
    let base = storage::string_coercion(body.get("server"));
    let input = body
        .get("items")
        .map_or_else(|| json!({}), |items| json!({"input": items}));
    let Ok(reply) = request_tool(&app, &base, "/api/extra/embeddings", &input).await else {
        return internal();
    };
    let Ok(data) = reply.json::<Value>().await else {
        return internal();
    };
    let Some(items) = data["data"].as_array() else {
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let mut embeddings: Vec<_> = items
        .iter()
        .map(|item| {
            item.as_array()
                .map_or(item, |list| list.first().unwrap_or(&Value::Null))
        })
        .collect();
    if embeddings.iter().any(|entry| entry.is_null()) {
        return internal();
    }
    embeddings.sort_by(|left, right| {
        let numeric = |field: &Value| field.as_f64().or_else(|| field.as_str()?.parse().ok());
        match (
            left.get("index").and_then(numeric),
            right.get("index").and_then(numeric),
        ) {
            (Some(left), Some(right)) => left.partial_cmp(&right).unwrap_or(Ordering::Equal),
            _ => Ordering::Equal,
        }
    });
    let model = data
        .get("model")
        .filter(|model| storage::truthy(model))
        .cloned()
        .unwrap_or_else(|| json!("unknown"));
    Json(json!({"model": model, "embeddings": embeddings.into_iter().map(|entry| &entry["embedding"]).collect::<Vec<_>>() })).into_response()
}

fn internal() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Html("Internal server error"),
    )
        .into_response()
}

async fn request_tool(
    app: &AppState,
    server: &str,
    path: &str,
    body: &Value,
) -> Result<reqwest::Response, FetchError> {
    let mut url = Url::parse(server).map_err(|_| FetchError::unknown("Invalid URL"))?;
    url.set_path(path);
    let args = provider_headers(
        app,
        "koboldcpp",
        server,
        None,
        headers("text/plain;charset=UTF-8"),
    )
    .await?;
    app.model_http
        .fetch(Method::POST, url.as_str(), args, Some(json_bytes(body)))
        .await
}
