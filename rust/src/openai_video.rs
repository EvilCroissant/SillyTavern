use std::{
    future::pending,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::ConnectInfo,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};

use crate::{
    AppState,
    accounts::Profile,
    model_compat::{headers, json_bytes, status},
    model_http::FetchError,
    network::ConnectionInfo,
    secrets, storage,
};

const VIDEOS: &str = "https://api.openai.com/v1/videos";
const ATTEMPTS: u64 = 30;

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/openai/generate-video", post(generate_video))
}

async fn generate_video(
    Profile(app): Profile,
    ConnectInfo(connection): ConnectInfo<ConnectionInfo>,
    body: Option<Json<Value>>,
) -> Response {
    let disconnected = Arc::new(AtomicBool::new(false));
    let close_signal = disconnected.clone();
    connection.replace_close_handler(move || close_signal.store(true, Ordering::Relaxed));
    let body = body.map_or_else(|| Value::Object(Map::new()), |Json(body)| body);

    // A connection can close during the current delay or fetch. Express keeps that
    // iteration alive and observes the abort flag at the start of the next one.
    let outcome = tokio::spawn(video_job(app, body, disconnected))
        .await
        .unwrap_or_else(|error| Err(FetchError::unknown(error.to_string())));
    match outcome {
        Ok(Some(response)) => response,
        Ok(None) => pending().await,
        Err(error) => {
            eprintln!("OpenAI video generation failed: {error}");
            failure("Internal server error")
        }
    }
}

fn failure(message: impl Into<String>) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, Html(message.into())).into_response()
}

async fn video_job(
    app: AppState,
    body: Value,
    disconnected: Arc<AtomicBool>,
) -> Result<Option<Response>, FetchError> {
    let profile = app.clone();
    let key = tokio::task::spawn_blocking(move || {
        secrets::active_secret(&profile, "api_key_openai", None)
    })
    .await
    .map_err(|error| FetchError::unknown(error.to_string()))?
    .map_err(|error| FetchError::unknown(error.1))?;
    let Some(key) = key.filter(|key| !key.is_empty()) else {
        return Ok(Some(status(StatusCode::BAD_REQUEST)));
    };

    let mut authorization = HeaderValue::from_str(&format!("Bearer {key}"))
        .map_err(|_| FetchError::unknown("Invalid Authorization header"))?;
    authorization.set_sensitive(true);
    let mut auth_headers = HeaderMap::new();
    auth_headers.insert(header::AUTHORIZATION, authorization);

    let mut create_headers = auth_headers.clone();
    create_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let mut payload = Map::new();
    if let Some(prompt) = body.get("prompt") {
        payload.insert("prompt".to_owned(), prompt.clone());
    }
    for (name, default) in [("model", "sora-2"), ("size", "720x1280"), ("seconds", "8")] {
        let value = body
            .get(name)
            .filter(|value| storage::truthy(value))
            .cloned()
            .unwrap_or_else(|| json!(default));
        payload.insert(name.to_owned(), value);
    }
    let creation = app
        .model_http
        .fetch(
            Method::POST,
            VIDEOS,
            create_headers,
            Some(json_bytes(&Value::Object(payload))),
        )
        .await?;
    if !creation.status().is_success() {
        return Ok(Some(upstream_failure(creation).await?));
    }
    let job = json_response(creation).await?;
    let Some(id) = job.get("id").filter(|id| storage::truthy(id)) else {
        return Ok(Some(failure("No video job ID returned")));
    };
    let job_url = format!("{VIDEOS}/{}", storage::string_coercion(Some(id)));
    let content_url = format!("{job_url}/content");

    for attempt in 0..ATTEMPTS {
        if disconnected.load(Ordering::Relaxed) {
            return Ok(Some(failure("Video generation aborted by client")));
        }
        tokio::time::sleep(Duration::from_secs(5 + attempt)).await;
        let poll = app
            .model_http
            .fetch(Method::GET, &job_url, auth_headers.clone(), None)
            .await?;
        if !poll.status().is_success() {
            return Ok(Some(upstream_failure(poll).await?));
        }
        let poll = json_response(poll).await?;
        if poll.is_null() {
            return Err(FetchError::unknown(
                "OpenAI video job polling returned null",
            ));
        }
        match poll["status"].as_str() {
            Some("failed") => return Ok(Some(failure("Video generation failed"))),
            Some("completed") => {
                let response = app
                    .model_http
                    .fetch(Method::GET, &content_url, auth_headers, None)
                    .await?;
                if !response.status().is_success() {
                    return Ok(Some(upstream_failure(response).await?));
                }
                let content = response_bytes(response).await?;
                return Ok(Some(
                    (
                        headers("application/json; charset=utf-8"),
                        Json(json!({"format": "mp4", "data": STANDARD.encode(content)})),
                    )
                        .into_response(),
                ));
            }
            _ => {}
        }
    }
    // The baseline leaves the client waiting after the last incomplete poll.
    Ok(None)
}

async fn response_bytes(response: reqwest::Response) -> Result<Bytes, FetchError> {
    response
        .bytes()
        .await
        .map_err(|error| FetchError::unknown(error.to_string()))
}

fn utf8_body(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
}

async fn json_response(response: reqwest::Response) -> Result<Value, FetchError> {
    let body = response_bytes(response).await?;
    serde_json::from_str(&utf8_body(&body)).map_err(|error| FetchError::unknown(error.to_string()))
}

async fn upstream_failure(response: reqwest::Response) -> Result<Response, FetchError> {
    let body = response_bytes(response).await?;
    Ok(failure(utf8_body(&body).into_owned()))
}
