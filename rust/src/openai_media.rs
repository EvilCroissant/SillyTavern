use axum::{
    Json, Router,
    http::{HeaderValue, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};

use crate::{
    AppState,
    accounts::Profile,
    model_compat::{headers, json_bytes, status},
    secrets, storage,
};

const IMAGE_URL: &str = "https://api.openai.com/v1/images/generations";
const VOICE_URL: &str = "https://api.openai.com/v1/audio/speech";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/openai/generate-image", post(generate_image))
        .route("/api/openai/generate-voice", post(generate_voice))
}

async fn generate_image(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(value)| value);
    generate(&app, IMAGE_URL, body)
        .await
        .unwrap_or_else(error_response)
}

async fn generate_voice(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or(Value::Null, |Json(value)| value);
    let mut request = json!({"response_format": "mp3"});
    if let Some(text) = body.get("text") {
        request["input"] = text.clone();
    }
    for (name, default) in [
        ("voice", json!("alloy")),
        ("speed", json!(1)),
        ("model", json!("tts-1")),
    ] {
        let value = &body[name];
        request[name] = if value.is_null() {
            default
        } else {
            value.clone()
        };
    }
    if storage::truthy(&body["instructions"]) {
        request["instructions"] = body["instructions"].clone();
    }
    generate(&app, VOICE_URL, request)
        .await
        .unwrap_or_else(error_response)
}

async fn generate(app: &AppState, url: &str, body: Value) -> Result<Response, StatusCode> {
    let profile = app.clone();
    let key = storage::blocking(move || secrets::active_secret(&profile, "api_key_openai", None))
        .await
        .map_err(internal)?
        .filter(|key| !key.is_empty())
        .ok_or(StatusCode::BAD_REQUEST)?;
    let mut authorization = HeaderValue::from_str(&format!("Bearer {key}")).map_err(internal)?;
    authorization.set_sensitive(true);
    let mut request_headers = headers("application/json");
    request_headers.insert(header::AUTHORIZATION, authorization);
    let result = app
        .model_http
        .fetch(Method::POST, url, request_headers, Some(json_bytes(&body)))
        .await
        .map_err(internal)?;
    let success = result.status().is_success();
    let bytes = result.bytes().await.map_err(internal)?;
    if success && url == VOICE_URL {
        return Ok((headers("audio/mpeg"), bytes).into_response());
    }

    // node-fetch decodes text as UTF-8 and strips its leading BOM.
    let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes));
    if !success {
        return Ok((StatusCode::INTERNAL_SERVER_ERROR, Html(text.into_owned())).into_response());
    }
    let value = serde_json::from_str::<Value>(&text).map_err(internal)?;
    Ok((headers("application/json; charset=utf-8"), Json(value)).into_response())
}

fn internal(_: impl Sized) -> StatusCode {
    StatusCode::INTERNAL_SERVER_ERROR
}

fn error_response(code: StatusCode) -> Response {
    if code == StatusCode::BAD_REQUEST {
        return status(code);
    }
    (code, Html("Internal server error")).into_response()
}
