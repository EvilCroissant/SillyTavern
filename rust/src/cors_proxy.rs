use axum::{
    Router,
    body::Bytes,
    extract::{FromRequest, Path, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::any,
};
use qs_rust::DecodeOptions;
use serde_json::Value;

use crate::{AppState, model_compat};

const DISABLED: &str =
    "CORS proxy is disabled. Enable it in config.yaml or use the --cors-proxy flag.";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/proxy/",
            any(|state, request| proxy(state, Path(String::new()), request)),
        )
        .route("/proxy/{*destination}", any(proxy))
}

async fn proxy(
    State(app): State<AppState>,
    Path(destination): Path<String>,
    request: Request,
) -> Response {
    if !app.cors_proxy_enabled {
        return (StatusCode::NOT_FOUND, Html(DISABLED)).into_response();
    }
    let protocol = if app.secure_cookies { "https" } else { "http" };
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("undefined");
    if destination.starts_with(&format!("{protocol}://{host}")) {
        return (
            StatusCode::BAD_REQUEST,
            Html("Circular requests are not allowed"),
        )
            .into_response();
    }

    let method = request.method().clone();
    let mut headers = outbound_headers(request.headers().clone());
    let body = if matches!(method, Method::POST | Method::PUT | Method::PATCH) {
        match proxy_body(request).await {
            Ok(bytes) => Some(bytes),
            Err(status) => {
                return (status, Html(status.canonical_reason().unwrap_or_default()))
                    .into_response();
            }
        }
    } else {
        None
    };
    if body.is_some() {
        headers
            .entry(header::CONTENT_TYPE)
            .or_insert(HeaderValue::from_static("text/plain;charset=UTF-8"));
    }
    match app
        .model_http
        .fetch(method, &destination, headers, body)
        .await
    {
        Ok(upstream) => model_compat::forward_stream(upstream, None).await,
        Err(error) => {
            eprintln!("CORS proxy request failed ({})", error.code);
            model_compat::status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

fn outbound_headers(mut headers: HeaderMap) -> HeaderMap {
    let nominated: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| name.trim().parse::<HeaderName>().ok())
        .collect();
    for name in nominated {
        headers.remove(name);
    }
    for name in [
        "x-csrf-token",
        "host",
        "referer",
        "origin",
        "cookie",
        "x-forwarded-for",
        "x-forwarded-protocol",
        "x-forwarded-proto",
        "x-forwarded-host",
        "x-real-ip",
        "sec-fetch-mode",
        "sec-fetch-site",
        "sec-fetch-dest",
        "connection",
        "content-length",
        "expect",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
    headers.insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static("gzip, deflate, br"),
    );
    headers
        .entry(header::ACCEPT)
        .or_insert(HeaderValue::from_static("*/*"));
    headers
}

async fn proxy_body(request: Request) -> Result<Bytes, StatusCode> {
    let media = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let json = media == "application/json";
    if !json && media != "application/x-www-form-urlencoded" {
        return Ok(Bytes::from_static(b"{}"));
    }
    let bytes = Bytes::from_request(request, &())
        .await
        .map_err(|error| error.status())?;
    if bytes.is_empty() {
        return Ok(Bytes::from_static(b"{}"));
    }
    let value = if json {
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        serde_json::from_slice::<Value>(bytes)
            .ok()
            .filter(|value| value.is_object() || value.is_array())
            .ok_or(StatusCode::BAD_REQUEST)?
    } else {
        let input = String::from_utf8_lossy(&bytes);
        let count = input.split('&').take(1001).count();
        if count > 1000 {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        let options = DecodeOptions::new()
            .with_depth(32)
            .with_strict_depth(true)
            .with_list_limit(count.max(100));
        qs_rust::from_str::<Value>(&input, &options).map_err(|_| StatusCode::BAD_REQUEST)?
    };
    Ok(model_compat::json_bytes(&value))
}
