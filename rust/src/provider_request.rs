use axum::{
    Json, Router,
    body::{Body, Bytes},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::{Instant, timeout_at};
use url::{Position, Url};

use crate::{AppState, accounts::Profile, chat_completion::custom, model_compat};

const RESERVED: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-api-key",
    "api-key",
    "host",
    "content-length",
    "connection",
    "transfer-encoding",
];

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/provider-request/send", post(send))
}

struct ProviderRequest {
    url: Url,
    method: Method,
    headers: HeaderMap,
    auth_header: HeaderName,
    prefix: String,
    body: Option<Bytes>,
}

fn valid_text(value: &str, limit: usize) -> bool {
    value.len() <= limit && value.bytes().all(|byte| (32..=126).contains(&byte))
}

fn header_name(name: &str) -> Option<HeaderName> {
    if name.len() > 64 {
        return None;
    }
    HeaderName::from_bytes(name.as_bytes()).ok()
}

fn parse(input: &Value) -> Result<ProviderRequest, String> {
    if !input.is_object() && !input.is_array() {
        return Err("The request description is missing.".into());
    }
    let url = Url::parse(&model_compat::trimmed(&input["url"]))
        .map_err(|_| "url must be a full web address.")?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("url must be an http or https address.".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("url must not contain a user name or password.".into());
    }
    let method = match input["method"].as_str() {
        _ if input["method"].is_null() => Method::POST,
        Some(s) if s.eq_ignore_ascii_case("GET") => Method::GET,
        Some(s) if s.eq_ignore_ascii_case("POST") => Method::POST,
        _ => return Err("method must be one of: GET, POST.".into()),
    };
    let auth = &input["auth"];
    let (auth_header, prefix) = if auth.is_null() || auth["mode"] == "bearer" {
        (header::AUTHORIZATION, "Bearer ")
    } else if auth["mode"] == "header" {
        let name = auth["name"]
            .as_str()
            .and_then(header_name)
            .ok_or("auth.name must be a valid header name.")?;
        let prefix = match &auth["prefix"] {
            Value::Null => "",
            Value::String(value) if valid_text(value, 32) => value,
            _ => return Err("auth.prefix must be a short text.".into()),
        };
        (name, prefix)
    } else {
        return Err("auth.mode must be \"bearer\" or \"header\".".into());
    };
    let mut headers = HeaderMap::new();
    if !input["headers"].is_null() {
        let entries = input["headers"]
            .as_object()
            .ok_or("headers must be an object.")?;
        for (name, value) in entries {
            let invalid = || format!("Header \"{name}\" is not valid.");
            let key = header_name(name).ok_or_else(invalid)?;
            let text = value
                .as_str()
                .filter(|s| valid_text(s, 2048))
                .ok_or_else(invalid)?;
            if RESERVED.contains(&key.as_str()) || key == auth_header {
                return Err(format!("Header \"{name}\" cannot be set by the caller."));
            }
            headers.append(key, HeaderValue::from_str(text).map_err(|_| invalid())?);
        }
    }
    let body = match &input["body"] {
        Value::Null => None,
        _ if method == Method::GET => return Err("A GET request cannot have a body.".into()),
        Value::String(text) => {
            headers
                .entry(header::CONTENT_TYPE)
                .or_insert(HeaderValue::from_static("text/plain; charset=utf-8"));
            Some(Bytes::copy_from_slice(text.as_bytes()))
        }
        value @ (Value::Object(_) | Value::Array(_)) => {
            headers
                .entry(header::CONTENT_TYPE)
                .or_insert(HeaderValue::from_static("application/json"));
            Some(model_compat::json_bytes(value))
        }
        _ => return Err("body must be an object or a text.".into()),
    };
    Ok(ProviderRequest {
        url,
        method,
        headers,
        auth_header,
        prefix: prefix.into(),
        body,
    })
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":message}))).into_response()
}

async fn send(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let input = body.map_or_else(|| json!({}), |Json(v)| v);
    let request = match parse(&input) {
        Ok(request) => request,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let deadline = Instant::now() + Duration::from_secs(300);
    match timeout_at(deadline, forward(&app, request, deadline)).await {
        Ok(Some(response)) => response,
        _ => error(
            StatusCode::BAD_GATEWAY,
            "The provider could not be reached.",
        ),
    }
}

async fn forward(
    app: &AppState,
    mut request: ProviderRequest,
    deadline: Instant,
) -> Option<Response> {
    let host = &request.url[Position::BeforeHost..Position::AfterPort];
    let key_name = format!("api_key_host_{}", host.to_ascii_lowercase());
    let key = custom::secret(app, &key_name, None).await.ok()?;
    let Some(key) = key.filter(|v| !v.is_empty()) else {
        return Some(error(
            StatusCode::BAD_REQUEST,
            &format!("No key is saved for {host}."),
        ));
    };
    let mut auth = HeaderValue::from_str(&format!("{}{key}", request.prefix)).ok()?;
    auth.set_sensitive(true);
    request.headers.insert(request.auth_header, auth);
    let mut upstream = app
        .model_http
        .fetch_with_redirect(
            request.method,
            request.url.as_str(),
            request.headers,
            request.body,
            false,
        )
        .await
        .ok()?;
    let status = upstream.status();
    let mut response = Response::builder()
        .header("x-provider-status", status.as_u16())
        .header(header::CACHE_CONTROL, "no-store");
    if let Some(content_type) = upstream.headers().get(header::CONTENT_TYPE) {
        response = response.header(header::CONTENT_TYPE, content_type);
    } else if !status.is_success() {
        response = response.header(header::CONTENT_TYPE, "text/html; charset=utf-8");
    }
    if !status.is_success() {
        // Keep enough bytes to cover 16K UTF-16 code units, including multibyte text.
        let mut bytes = Vec::new();
        while let Some(chunk) = upstream.chunk().await.ok()? {
            let remaining = (3 * 16384 - bytes.len()).min(chunk.len());
            bytes.extend_from_slice(&chunk[..remaining]);
            if bytes.len() == 3 * 16384 {
                break;
            }
        }
        let text = String::from_utf8_lossy(&bytes).replace(&key, "[redacted key]");
        let units: Vec<_> = text.encode_utf16().take(16384).collect();
        return response
            .status(StatusCode::BAD_GATEWAY)
            .body(Body::from(String::from_utf16_lossy(&units)))
            .ok();
    }
    let stream = upstream
        .bytes_stream()
        .take_until(tokio::time::sleep_until(deadline));
    response.body(Body::from_stream(stream)).ok()
}
