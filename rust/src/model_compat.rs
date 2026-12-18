use std::borrow::Cow;

use axum::{
    Json,
    body::{Body, Bytes},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use futures_util::{StreamExt, stream};
use hyper::ext::ReasonPhrase;
use reqwest::{Method, Url};
use serde_json::{Map, Value, json};

use crate::{
    App, AppState, catalog,
    model_http::{FetchError, ModelHttp},
    secrets, storage,
};

pub fn encode_uri_component(value: &str) -> String {
    use std::fmt::Write;
    let mut result = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            result.push(char::from(byte));
        } else {
            write!(result, "%{byte:02X}").expect("writing to a string");
        }
    }
    result
}

pub fn valid_host_label(label: &str) -> bool {
    (1..=63).contains(&label.len())
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

pub fn https_on_domain(url: &str, domains: &[&str]) -> bool {
    Url::parse(url).is_ok_and(|parsed| {
        parsed.scheme() == "https"
            && parsed.domain().is_some_and(|host| {
                domains.iter().any(|domain| {
                    host == *domain
                        || host
                            .strip_suffix(domain)
                            .is_some_and(|prefix| prefix.ends_with('.'))
                })
            })
    })
}

pub fn nanogpt_api(app: &App) -> &'static str {
    if catalog::config_bool(&app.config, "nanogpt.useDirectApi", false) {
        "https://api.nano-gpt.com/api"
    } else {
        "https://nano-gpt.com/api"
    }
}

pub fn client_name_headers(headers: &mut HeaderMap) {
    for name in ["user-agent", "x-title"] {
        headers
            .entry(name)
            .or_insert(HeaderValue::from_static("SillyTavern"));
    }
}

pub fn trim_v1(base: &str) -> &str {
    let base = base.strip_suffix('/').unwrap_or(base);
    base.strip_suffix("/v1").unwrap_or(base)
}

pub fn trimmed(value: &Value) -> String {
    if value.is_null() {
        String::new()
    } else {
        storage::string_coercion(Some(value))
    }
}

pub fn status(code: StatusCode) -> Response {
    (code, code.canonical_reason().unwrap_or_default()).into_response()
}

pub fn json_error(code: StatusCode) -> Response {
    (code, Json(json!({"error": true}))).into_response()
}

pub fn send_json_value(value: Value) -> Response {
    match value {
        Value::String(text) => Html(text).into_response(),
        Value::Null => StatusCode::OK.into_response(),
        _ => Json(value).into_response(),
    }
}

pub fn headers(content_type: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if !content_type.is_empty() {
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    }
    headers
}

pub fn apply_request_overrides(
    app: &App,
    destination: &str,
    headers: &mut HeaderMap,
) -> Result<(), FetchError> {
    let Ok(url) = Url::parse(destination) else {
        return Ok(());
    };
    let host = &url[url::Position::BeforeHost..url::Position::AfterPort];
    let settings = catalog::config_json(&app.config, "requestOverrides", json!([]));
    let selected = settings.as_array().into_iter().flatten().find(|entry| {
        entry["hosts"]
            .as_array()
            .is_some_and(|hosts| hosts.iter().any(|value| value == host))
    });
    if let Some(overrides) = selected.and_then(|entry| entry["headers"].as_object()) {
        for (name, value) in overrides {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| FetchError::unknown("Invalid header name"))?;
            let value = HeaderValue::from_str(&storage::string_coercion(Some(value)))
                .map_err(|_| FetchError::unknown("Invalid header value"))?;
            headers.insert(name, value);
        }
    }
    Ok(())
}

pub async fn provider_headers(
    app: &AppState,
    provider: &str,
    destination: &str,
    id: Option<&str>,
    mut headers: HeaderMap,
) -> Result<HeaderMap, FetchError> {
    if matches!(provider, "openrouter" | "featherless") {
        headers.insert(
            "http-referer",
            HeaderValue::from_static("https://sillytavern.app"),
        );
        headers.insert("x-title", HeaderValue::from_static("SillyTavern"));
    }
    let api_key = match provider {
        "mancer" => Some("api_key_mancer"),
        "vllm" => Some("api_key_vllm"),
        "aphrodite" => Some("api_key_aphrodite"),
        "tabby" => Some("api_key_tabby"),
        "togetherai" => Some("api_key_togetherai"),
        "ooba" => Some("api_key_ooba"),
        "infermaticai" => Some("api_key_infermaticai"),
        "dreamgen" => Some("api_key_dreamgen"),
        "openrouter" => Some("api_key_openrouter"),
        "koboldcpp" => Some("api_key_koboldcpp"),
        "llamacpp" => Some("api_key_llamacpp"),
        "featherless" => Some("api_key_featherless"),
        "huggingface" => Some("api_key_huggingface"),
        "generic" => Some("api_key_generic"),
        _ => None,
    };
    if let Some(key) = api_key {
        let (app, id) = (app.clone(), id.map(str::to_owned));
        let secret = storage::blocking(move || secrets::active_secret(&app, key, id.as_deref()))
            .await
            .map_err(|error| FetchError::unknown(error.1))?;
        if let Some(secret) = secret.filter(|key| !key.is_empty()) {
            headers.insert(
                header::AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {secret}"))
                    .map_err(|_| FetchError::unknown("Invalid authorization value"))?,
            );
            if matches!(provider, "mancer" | "aphrodite" | "tabby") {
                headers.insert(
                    "x-api-key",
                    HeaderValue::from_str(&secret)
                        .map_err(|_| FetchError::unknown("Invalid authorization value"))?,
                );
            }
        }
    }
    apply_request_overrides(app, destination, &mut headers)?;
    client_name_headers(&mut headers);
    Ok(headers)
}

pub fn select_fields(value: &Value, names: &[&str]) -> Map<String, Value> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, _)| names.contains(&name.as_str()))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

pub fn json_bytes(body: &Value) -> Bytes {
    Bytes::from(body.to_string())
}

pub fn parse_failure(error: reqwest::Error) -> FetchError {
    FetchError::unknown(error.without_url().to_string())
}

pub fn upstream_status_text(response: &reqwest::Response) -> Cow<'static, str> {
    match response.extensions().get::<ReasonPhrase>() {
        Some(reason) => Cow::Owned(
            reason
                .as_bytes()
                .iter()
                .map(|byte| char::from(*byte))
                .collect(),
        ),
        None => Cow::Borrowed(response.status().canonical_reason().unwrap_or_default()),
    }
}

pub struct AbortOnDrop {
    client: ModelHttp,
    destination: Option<String>,
    headers: HeaderMap,
}

impl AbortOnDrop {
    pub fn new(client: &ModelHttp, destination: String, headers: HeaderMap) -> Self {
        Self {
            client: client.clone(),
            destination: Some(destination),
            headers,
        }
    }

    pub fn finish(&mut self) {
        self.destination = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(destination) = self.destination.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let client = self.client.clone();
            let headers = std::mem::take(&mut self.headers);
            runtime.spawn(async move {
                let _ = client
                    .fetch(Method::POST, &destination, headers, None)
                    .await;
            });
        }
    }
}

pub async fn forward_stream(upstream: reqwest::Response, abort: Option<AbortOnDrop>) -> Response {
    forward_stream_with_error(upstream, abort, |value| value).await
}

pub async fn forward_stream_with_error(
    upstream: reqwest::Response,
    mut abort: Option<AbortOnDrop>,
    transform: impl FnOnce(String) -> String,
) -> Response {
    let original_status = upstream.status();
    let status = if original_status == StatusCode::UNAUTHORIZED {
        StatusCode::BAD_REQUEST
    } else {
        original_status
    };
    let reason = upstream
        .extensions()
        .get::<ReasonPhrase>()
        .and_then(|reason| ReasonPhrase::try_from(reason.as_bytes()).ok())
        .or_else(|| {
            (original_status != status).then(|| ReasonPhrase::from_static(b"Unauthorized"))
        });
    let mut response = if !original_status.is_success() {
        let body = upstream.text().await.map(transform).unwrap_or_default();
        if let Some(guard) = &mut abort {
            guard.finish();
        }
        (status, Body::from(body)).into_response()
    } else {
        let bytes = Box::pin(upstream.bytes_stream());
        let body = stream::unfold((bytes, abort), |(mut bytes, mut abort)| async move {
            match bytes.next().await {
                Some(Ok(chunk)) => Some((Ok::<_, reqwest::Error>(chunk), (bytes, abort))),
                Some(Err(error)) => {
                    if let Some(guard) = &mut abort {
                        guard.finish();
                    }
                    Some((Err(error), (bytes, abort)))
                }
                None => {
                    if let Some(guard) = &mut abort {
                        guard.finish();
                    }
                    None
                }
            }
        });
        (status, Body::from_stream(body)).into_response()
    };
    if let Some(reason) = reason {
        response.extensions_mut().insert(reason);
    }
    response
}
