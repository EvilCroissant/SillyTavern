use std::{collections::HashSet, time::Duration};

use crate::{AppState, accounts::Profile, chat_completion::custom, model_compat, storage};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use futures_util::{StreamExt, stream};
use serde_json::{Map, Value, json};
use tokio::time::{Instant, timeout_at};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/speech/fish-audio/voices", post(voices))
        .route("/api/speech/fish-audio/synthesize", post(synthesize))
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":message}))).into_response()
}

fn unavailable() -> Response {
    error(
        StatusCode::BAD_GATEWAY,
        "Could not complete the Fish Audio request.",
    )
}

fn timed_out() -> Response {
    error(StatusCode::GATEWAY_TIMEOUT, "Fish Audio request timed out.")
}

fn invalid(message: &str) -> Response {
    error(StatusCode::BAD_REQUEST, message)
}

fn identifier(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| {
        (1..=128).contains(&s.len())
            && s.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    })
}

async fn headers(app: &AppState) -> Result<HeaderMap, Response> {
    let key = custom::secret(app, "api_key_fish_audio", None)
        .await
        .map_err(|_| unavailable())?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| invalid("Set a Fish Audio API key first."))?;
    let mut headers = HeaderMap::new();
    custom::bearer(&mut headers, &key).map_err(|_| unavailable())?;
    Ok(headers)
}

async fn upstream(
    app: &AppState,
    path: &str,
    headers: HeaderMap,
    body: Option<Bytes>,
) -> Result<reqwest::Response, Response> {
    let method = if body.is_some() {
        Method::POST
    } else {
        Method::GET
    };
    let result = app
        .model_http
        .fetch(
            method,
            &format!("https://api.fish.audio{path}"),
            headers,
            body,
        )
        .await
        .map_err(|_| unavailable())?;
    let status = result.status();
    if status.is_success() {
        return Ok(result);
    }
    let fallback = format!("Fish Audio request failed (HTTP {}).", status.as_u16());
    let message = match status.as_u16() {
        401 => "Fish Audio rejected the API key.",
        402 => "Fish Audio credits are exhausted.",
        403 => "Fish Audio denied access to this resource.",
        404 => "Fish Audio voice or resource was not found.",
        422 => "Fish Audio rejected the synthesis parameters.",
        429 => "Fish Audio rate limit reached. Try again later.",
        _ => &fallback,
    };
    let code = match status.as_u16() {
        401 => StatusCode::BAD_REQUEST,
        503 => status,
        500.. => StatusCode::BAD_GATEWAY,
        _ => status,
    };
    let mut response = error(code, message);
    if matches!(status.as_u16(), 429 | 503)
        && let Some(value) = result.headers().get(header::RETRY_AFTER)
        && let Ok(text) = value.to_str()
        && (1..=64).contains(&text.len())
        && (text.bytes().all(|c| c.is_ascii_digit())
            || chrono::DateTime::parse_from_rfc2822(text).is_ok()
            || chrono::DateTime::parse_from_rfc3339(text).is_ok())
    {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, value.clone());
    }
    Err(response)
}

async fn voices(Profile(app): Profile) -> Response {
    let deadline = Instant::now() + Duration::from_secs(30);
    match timeout_at(deadline, list(&app)).await {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(response)) => response,
        Err(_) => timed_out(),
    }
}

async fn list(app: &AppState) -> Result<Value, Response> {
    let headers = headers(app).await?;
    let mut voices = Map::new();
    let mut seen = HashSet::new();
    let mut count = 0;
    let mut complete = false;
    let mut window_limited = false;
    for page_number in 1..=50 {
        let path =
            format!("/model?self=true&page_size=100&page_number={page_number}&sort_by=created_at");
        let mut result = upstream(app, &path, headers.clone(), None).await?;
        let mut data = Vec::new();
        while let Some(chunk) = result.chunk().await.map_err(|_| unavailable())? {
            if data.len() + chunk.len() > 8 * 1024 * 1024 {
                return Err(unavailable());
            }
            data.extend_from_slice(&chunk);
        }
        let page: Value = serde_json::from_slice(&data).map_err(|_| unavailable())?;
        let items = page["items"].as_array().ok_or_else(|| {
            error(
                StatusCode::BAD_GATEWAY,
                "Fish Audio returned an invalid voice list.",
            )
        })?;
        let previous = seen.len();
        count += items.len();
        window_limited |= page["window_limited"] == true;
        for item in items {
            let Some(id) = identifier(&item["_id"]) else {
                continue;
            };
            seen.insert(id.to_owned());
            if item["type"] != "tts"
                || item["state"] != "trained"
                || storage::truthy(&item["dmca_taken_down"])
                || storage::truthy(&item["takedown_category"])
            {
                continue;
            }
            let title = model_compat::trimmed(&item["title"]);
            let units: Vec<_> = title.encode_utf16().take(100).collect();
            voices.insert(
                id.to_owned(),
                json!({"id":id,"name":String::from_utf16_lossy(&units)}),
            );
        }
        let has_more = page["has_more"].as_bool().unwrap_or_else(|| {
            if page["total_is_exact"] != false
                && let Some(total) = page["total"].as_i64()
                && total.unsigned_abs() <= 9_007_199_254_740_991
            {
                (count as i64) < total
            } else {
                items.len() == 100
            }
        });
        if !has_more {
            complete = !window_limited;
            break;
        }
        if seen.len() == previous {
            break;
        }
    }
    Ok(json!({"voices":voices.into_values().collect::<Vec<_>>(),"complete":complete}))
}

async fn synthesize(Profile(app): Profile, input: Option<Json<Value>>) -> Response {
    let deadline = Instant::now() + Duration::from_secs(300);
    let body = input.map_or(Value::Null, |Json(v)| v);
    match timeout_at(deadline, audio(&app, &body, deadline)).await {
        Ok(Ok(response) | Err(response)) => response,
        Err(_) => timed_out(),
    }
}

async fn audio(app: &AppState, body: &Value, deadline: Instant) -> Result<Response, Response> {
    let mut headers = headers(app).await?;
    let text = body["text"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| invalid("Text is required."))?;
    let reference = identifier(&body["reference_id"])
        .ok_or_else(|| invalid("A valid Fish Audio reference ID is required."))?;
    let model = body
        .get("model")
        .map_or(Some("drama-3"), identifier)
        .ok_or_else(|| invalid("A valid Fish Audio model is required."))?;
    let latency = body
        .get("latency")
        .map_or(Some("balanced"), Value::as_str)
        .filter(|s| matches!(*s, "normal" | "balanced" | "low"))
        .ok_or_else(|| invalid("Latency must be normal, balanced, or low."))?;
    let speed = body.get("speed").cloned().unwrap_or(json!(1));
    let temperature = body.get("temperature").cloned().unwrap_or(json!(0.7));
    let top_p = body.get("top_p").cloned().unwrap_or(json!(0.7));
    for (name, value, min, max) in [
        ("Speed", &speed, 0.5, 2.0),
        ("Temperature", &temperature, 0.0, 1.0),
        ("Top P", &top_p, 0.0, 1.0),
    ] {
        if !value.as_f64().is_some_and(|v| (min..=max).contains(&v)) {
            return Err(invalid(&format!(
                "{name} must be a number from {min} to {max}."
            )));
        }
    }
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(
        "model",
        HeaderValue::from_str(model).map_err(|_| unavailable())?,
    );
    let payload = json!({"text":text, "reference_id":reference,"format":"mp3","latency":latency,"temperature":temperature,"top_p":top_p,"prosody":{"speed":speed}});
    let result = upstream(
        app,
        "/v1/tts",
        headers,
        Some(model_compat::json_bytes(&payload)),
    )
    .await?;
    let mime = result
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim();
    if !mime.eq_ignore_ascii_case("audio/mpeg") && !mime.eq_ignore_ascii_case("audio/mp3") {
        return Err(error(
            StatusCode::BAD_GATEWAY,
            "Fish Audio returned a non-audio response.",
        ));
    }
    let mut chunks = result.bytes_stream();
    let first = loop {
        let Some(chunk) = chunks.next().await else {
            return Err(error(
                StatusCode::BAD_GATEWAY,
                "Fish Audio returned empty audio.",
            ));
        };
        let bytes = chunk.map_err(|_| unavailable())?;
        if !bytes.is_empty() {
            break bytes;
        }
    };
    let stream = stream::once(async { Ok(first) })
        .chain(chunks)
        .take_until(tokio::time::sleep_until(deadline));
    Ok((
        [
            (header::CONTENT_TYPE, "audio/mpeg"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Body::from_stream(stream),
    )
        .into_response())
}
