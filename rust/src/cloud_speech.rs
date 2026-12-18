use axum::{
    Json, Router,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::post,
};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};

use crate::{
    AppState,
    accounts::Profile,
    files::decode_base64,
    model_compat::{headers, json_bytes, status, upstream_status_text},
    secrets, storage,
};

const MINIMAX_HOST: &str = "https://api.minimax.io";
const VOLCENGINE_HOST: &str = "https://openspeech.bytedance.com/api/v3/tts/unidirectional";
const POLLINATIONS_HOST: &str = "https://gen.pollinations.ai";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/minimax/generate-voice", post(minimax))
        .route("/api/volcengine/generate-voice", post(volcengine))
        .route("/api/speech/pollinations/voices", post(pollinations_voices))
        .route(
            "/api/speech/pollinations/generate",
            post(pollinations_generate),
        )
        .route("/api/openai/custom/generate-voice", post(custom_openai))
}

async fn secret(app: &AppState, key: &'static str) -> Result<Option<String>, crate::ApiError> {
    let app = app.clone();
    storage::blocking(move || secrets::active_secret(&app, key, None)).await
}

fn bearer(key: &str) -> Result<HeaderValue, http_error::InvalidHeaderValue> {
    let mut value = HeaderValue::from_str(&format!("Bearer {key}"))?;
    value.set_sensitive(true);
    Ok(value)
}

fn json_request(key: &str) -> Result<HeaderMap, http_error::InvalidHeaderValue> {
    let mut headers = headers("application/json");
    headers.insert(header::AUTHORIZATION, bearer(key)?);
    Ok(headers)
}

use axum::http::header as http_error;

fn or<'a>(body: &'a Value, name: &str, default: &'a Value) -> &'a Value {
    body.get(name)
        .filter(|value| storage::truthy(value))
        .unwrap_or(default)
}

fn audio(bytes: impl IntoResponse, mime: &'static str) -> Response {
    (headers(mime), bytes).into_response()
}

fn html_error(message: impl Into<String>) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, Html(message.into())).into_response()
}

fn node_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).into_owned()
}

fn input(body: Option<Json<Value>>) -> Value {
    body.map_or_else(|| json!({}), |Json(value)| value)
}

async fn custom_openai(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = input(body);
    let key = match secret(&app, "api_key_custom_openai_tts").await {
        Ok(key) => key.unwrap_or_default(),
        Err(_) => return html_error("Internal server error"),
    };
    if !storage::truthy(&body["provider_endpoint"]) {
        return status(StatusCode::BAD_REQUEST);
    }
    let url = storage::string_coercion(body.get("provider_endpoint"));
    let mut request = json!({});
    for (name, default) in [
        ("input", json!("")),
        ("response_format", json!("mp3")),
        ("voice", json!("alloy")),
        ("speed", json!(1)),
        ("model", json!("tts-1")),
    ] {
        request[name] = body
            .get(name)
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or(default);
    }
    let Ok(headers) = json_request(&key) else {
        return html_error("Internal server error");
    };
    match app
        .model_http
        .fetch(Method::POST, &url, headers, Some(json_bytes(&request)))
        .await
    {
        Ok(response) => {
            let success = response.status().is_success();
            match response.bytes().await {
                Ok(bytes) if success => audio(bytes, "audio/mpeg"),
                Ok(bytes) => html_error(node_text(&bytes)),
                Err(_) => html_error("Internal server error"),
            }
        }
        Err(_) => html_error("Internal server error"),
    }
}

fn minimax_error(code: StatusCode, message: impl Into<Value>) -> Response {
    (code, Json(json!({ "error": message.into() }))).into_response()
}

fn minimax_internal(message: impl Into<Value>) -> Response {
    minimax_error(StatusCode::INTERNAL_SERVER_ERROR, message)
}

fn minimax_api_error(body: &Value) -> Option<String> {
    let base = &body["base_resp"];
    let code = base["status_code"].as_f64();
    if !storage::truthy(base) || code == Some(0.0) {
        return None;
    }
    Some(if code == Some(1004.0) {
        "Authentication failed - Please check your API key and API host".into()
    } else {
        format!(
            "API Error: {}",
            storage::string_coercion(base.get("status_msg"))
        )
    })
}

fn minimax_mime(format: &Value) -> &'static str {
    match format.as_str() {
        Some("wav") => "audio/wav",
        Some("pcm") => "audio/pcm",
        Some("flac") => "audio/flac",
        Some("aac") => "audio/aac",
        _ => "audio/mpeg",
    }
}

fn js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\t'..='\r' | ' ' | '\u{00a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
            | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

fn js_number(value: &Value) -> f64 {
    if matches!(value, Value::String(_) | Value::Array(_)) {
        let text = storage::string_coercion(Some(value));
        let text = text.trim_matches(js_whitespace);
        let (radix, digits) = match text.as_bytes() {
            [b'0', b'x' | b'X', ..] => (16, &text[2..]),
            [b'0', b'o' | b'O', ..] => (8, &text[2..]),
            [b'0', b'b' | b'B', ..] => (2, &text[2..]),
            _ => {
                return if text.is_empty() {
                    0.0
                } else {
                    text.parse().unwrap_or(f64::NAN)
                };
            }
        };
        if digits.is_empty() {
            return f64::NAN;
        }
        return digits.chars().fold(0.0, |number, digit| {
            number * f64::from(radix) + digit.to_digit(radix).map_or(f64::NAN, f64::from)
        });
    }
    storage::number_coercion(Some(value))
}

fn minimax_hex(value: &Value) -> Result<Vec<u8>, &'static str> {
    let text = value.as_str().ok_or("Invalid audio data format")?;
    let digits: String = text
        .strip_prefix("0x")
        .unwrap_or(text)
        .chars()
        .filter(|character| !js_whitespace(*character))
        .collect();
    if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("Invalid audio data format");
    }
    if digits.is_empty() {
        return Err("Invalid hex string format");
    }
    let digits = if digits.len().is_multiple_of(2) {
        digits
    } else {
        format!("0{digits}")
    };
    Ok(digits
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let high = char::from(pair[0]).to_digit(16).unwrap_or_default();
            let low = char::from(pair[1]).to_digit(16).unwrap_or_default();
            (high * 16 + low) as u8
        })
        .collect())
}

async fn minimax(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = input(body);
    let key = match secret(&app, "api_key_minimax").await {
        Ok(key) => key,
        Err(_) => return minimax_internal("Internal server error"),
    };
    let Some(key) = key.filter(|key| {
        !key.is_empty() && storage::truthy(&body["text"]) && storage::truthy(&body["voiceId"])
    }) else {
        return minimax_error(
            StatusCode::BAD_REQUEST,
            "Missing required parameters: text, voiceId, and apiKey are required",
        );
    };
    let default_format = json!("mp3");
    let format = body.get("format").unwrap_or(&default_format);
    let number = |name, default| body.get(name).map_or(default, js_number);
    let mut request = json!({
        "model": body.get("model").cloned().unwrap_or_else(|| json!("speech-02-hd")),
        "text": body["text"],
        "stream": false,
        "voice_setting": {
            "voice_id": body["voiceId"],
            "speed": number("speed", 1.0),
            "vol": number("volume", 1.0),
            "pitch": number("pitch", 1.0),
        },
        "audio_setting": {
            "sample_rate": number("audioSampleRate", 32000.0),
            "bitrate": number("bitrate", 128000.0),
            "format": format,
            "channel": 1,
        },
    });
    if storage::truthy(&body["language"]) {
        request["lang"] = body["language"].clone();
    }
    let default_host = json!(MINIMAX_HOST);
    let host = storage::string_coercion(Some(body.get("apiHost").unwrap_or(&default_host)));
    let url = format!("{host}/v1/t2a_v2");
    let Ok(mut headers) = json_request(&key) else {
        return minimax_internal("Internal server error");
    };
    headers.insert("mm-api-source", HeaderValue::from_static("SillyTavern-TTS"));
    let Ok(upstream) = app
        .model_http
        .fetch(Method::POST, &url, headers, Some(json_bytes(&request)))
        .await
    else {
        return minimax_internal("Internal server error");
    };
    let code = upstream.status();
    let data = match upstream
        .bytes()
        .await
        .ok()
        .and_then(|bytes| serde_json::from_str::<Value>(&node_text(&bytes)).ok())
    {
        Some(data) => data,
        None if code.is_success() => {
            return minimax_internal("Invalid response format from MiniMax API");
        }
        // node-fetch has already consumed the response when its JSON decoding fails.
        None => {
            return minimax_internal(format!(
                "HTTP {}: Unable to read error details",
                code.as_u16()
            ));
        }
    };
    if let Some(error) = minimax_api_error(&data) {
        return minimax_internal(error);
    }
    if !code.is_success() {
        if data.is_null() {
            return minimax_internal(format!(
                "HTTP {}: Unable to read error details",
                code.as_u16()
            ));
        }
        for field in [&data["error"]["message"], &data["message"], &data["detail"]] {
            if storage::truthy(field) {
                return minimax_internal(field.clone());
            }
        }
        return minimax_internal(format!("HTTP {}", code.as_u16()));
    }
    if data.is_null() {
        return minimax_internal("Internal server error");
    }
    let output = &data["data"];
    let mime = minimax_mime(format);
    if storage::truthy(&output["audio"]) {
        return match minimax_hex(&output["audio"]) {
            Ok(bytes) => audio(bytes, mime),
            Err(error) => minimax_internal(error),
        };
    }
    if storage::truthy(&output["url"]) {
        let url = storage::string_coercion(output.get("url"));
        return match app
            .model_http
            .fetch(Method::GET, &url, HeaderMap::new(), None)
            .await
        {
            Ok(response) if !response.status().is_success() => minimax_internal(format!(
                "Failed to fetch audio from URL: {}",
                response.status().as_u16()
            )),
            Ok(response) => match response.bytes().await {
                Ok(bytes) => audio(bytes, mime),
                Err(error) => {
                    minimax_internal(format!("Failed to fetch audio: {}", error.without_url()))
                }
            },
            Err(error) => minimax_internal(format!("Failed to fetch audio: {error}")),
        };
    }
    let message = [&data["base_resp"]["status_msg"], &data["error"]["message"]]
        .into_iter()
        .find(|value| storage::truthy(value))
        .map_or_else(
            || "Unknown error".into(),
            |value| storage::string_coercion(Some(value)),
        );
    minimax_internal(format!("API Error: {message}"))
}

fn js_parse_int(value: &Value) -> f64 {
    let text = storage::string_coercion(Some(value));
    let text = text.trim_start_matches(js_whitespace);
    let (sign, digits) = match text.as_bytes().first() {
        Some(b'-') => (-1.0, &text[1..]),
        Some(b'+') => (1.0, &text[1..]),
        _ => (1.0, text),
    };
    let (radix, digits) = digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
        .map_or((10, digits), |digits| (16, digits));
    let mut digits = digits.chars().map_while(|digit| digit.to_digit(radix));
    let Some(first) = digits.next() else {
        return f64::NAN;
    };
    sign * digits.fold(f64::from(first), |number, digit| {
        number * f64::from(radix) + f64::from(digit)
    })
}

fn volcengine_error(error: impl std::fmt::Display) -> Response {
    html_error(format!("TTS Generation Failed: {error}"))
}

fn buffer_from(value: &Value) -> Result<Vec<u8>, String> {
    if let Some(text) = value.as_str() {
        return decode_base64(text).map_err(|_| "TypeError: Invalid base64 data".into());
    }
    let bytes = if value["type"] == "Buffer" {
        &value["data"]
    } else {
        value
    };
    bytes.as_array()
        .map(|items| items.iter().map(|item| js_number(item).trunc().rem_euclid(256.0) as u8).collect())
        .ok_or_else(|| {
            format!("TypeError [ERR_INVALID_ARG_TYPE]: The first argument must be of type string or an instance of Buffer, ArrayBuffer, or Array or an Array-like Object. Received type {} ({})",
                if value.is_boolean() { "boolean" } else { "number" }, storage::string_coercion(Some(value)))
        })
}

fn volcengine_line(line: &[u8], output: &mut Vec<u8>, final_line: bool) -> Result<(), String> {
    let text = String::from_utf8_lossy(line);
    if text.trim_matches(js_whitespace).is_empty() {
        return Ok(());
    }
    let value = match serde_json::from_str::<Value>(&text) {
        Ok(value) if !value.is_null() => value,
        Ok(_) if final_line => return Err("Error parsing final Volcengine TTS stream line: TypeError: Cannot destructure property 'code' of 'JSON.parse(...)' as it is null.".into()),
        Err(error) if final_line => {
            let message = if error.is_eof() { "Unexpected end of JSON input".into() } else { error.to_string() };
            return Err(format!("Error parsing final Volcengine TTS stream line: SyntaxError: {message}"));
        }
        _ => return Ok(()),
    };
    if !matches!(value["code"].as_f64(), Some(0.0 | 20_000_000.0)) {
        return Err(format!(
            "Volcengine TTS stream line code {}, {}",
            storage::string_coercion(value.get("code")),
            storage::string_coercion(value.get("message"))
        ));
    }
    if storage::truthy(&value["data"]) {
        match buffer_from(&value["data"]) {
            Ok(bytes) => output.extend(bytes),
            Err(error) if final_line => {
                return Err(format!(
                    "Error parsing final Volcengine TTS stream line: {error}"
                ));
            }
            Err(_) => {}
        }
    }
    Ok(())
}

async fn volcengine(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = input(body);
    let default_url = json!(VOLCENGINE_HOST);
    let url = storage::string_coercion(Some(or(&body, "provider_endpoint", &default_url)));
    if !crate::model_compat::https_on_domain(&url, &["bytedance.com", "volces.com"]) {
        return (
            StatusCode::BAD_REQUEST,
            axum::response::Html("Volcengine endpoint must be an HTTPS URL on a Volcengine domain"),
        )
            .into_response();
    }
    let (app_id, access_key) = tokio::join!(
        secret(&app, "volcengine_app_id"),
        secret(&app, "volcengine_access_key")
    );
    let (Some(app_id), Some(access_key)) = (
        app_id.ok().flatten().filter(|value| !value.is_empty()),
        access_key.ok().flatten().filter(|value| !value.is_empty()),
    ) else {
        return status(StatusCode::FORBIDDEN);
    };
    if ["resource_id", "text", "voice_speaker"]
        .iter()
        .any(|name| !storage::truthy(&body[name]))
    {
        return status(StatusCode::BAD_REQUEST);
    }
    let additions = json!({
        "mute_cut_threshold": "400", "mute_cut_remain_ms": "1",
        "explicit_language": "crosslingual", "enable_language_detector": true,
        "disable_markdown_filter": true, "cache_config": {"use_cache": true, "text_type": 1},
    });
    let request = json!({"req_params": {
        "text": body["text"],
        "speaker": body["voice_speaker"],
        "audio_params": {"format": "mp3", "speech_rate": js_parse_int(or(&body, "speed", &json!("0")))},
        "additions": additions.to_string(),
    }});
    let mut request_headers = headers("application/json");
    for (name, value) in [
        ("x-api-app-id", app_id),
        ("x-api-access-key", access_key),
        (
            "x-api-resource-id",
            storage::string_coercion(body.get("resource_id")),
        ),
    ] {
        let Ok(mut value) = HeaderValue::from_str(&value) else {
            return volcengine_error(format!("TypeError: Invalid header {name}"));
        };
        value.set_sensitive(true);
        request_headers.insert(name, value);
    }
    let mut response = match app
        .model_http
        .fetch(
            Method::POST,
            &url,
            request_headers,
            Some(json_bytes(&request)),
        )
        .await
    {
        Ok(response) => response,
        Err(error) => return volcengine_error(format!("FetchError: {error}")),
    };
    if !response.status().is_success() {
        let log_id = response
            .headers()
            .get("x-tt-logid")
            .cloned()
            .unwrap_or_else(|| HeaderValue::from_static(""));
        return (
            [("x-tt-logid", log_id)],
            volcengine_error(upstream_status_text(&response)),
        )
            .into_response();
    }
    let mut pending = Vec::new();
    let mut output = Vec::new();
    let mut first_line = true;
    loop {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(error) => {
                return volcengine_error(format!("Error reading Volcengine TTS stream: {error}"));
            }
        };
        let mut fragments = chunk.split(|byte| *byte == b'\n').peekable();
        while let Some(fragment) = fragments.next() {
            pending.extend_from_slice(fragment);
            if fragments.peek().is_some() {
                let line = if first_line {
                    pending.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&pending)
                } else {
                    &pending
                };
                if let Err(error) = volcengine_line(line, &mut output, false) {
                    return volcengine_error(error);
                }
                first_line = false;
                pending.clear();
            }
        }
    }
    let tail = if first_line {
        pending.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&pending)
    } else {
        &pending
    };
    if let Err(error) = volcengine_line(tail, &mut output, true) {
        return volcengine_error(error);
    }
    audio(output, "audio/mpeg")
}

async fn pollinations_call(
    app: &AppState,
    method: Method,
    path: &str,
    headers: HeaderMap,
    body: Option<Value>,
) -> Result<Value, StatusCode> {
    let failure = StatusCode::INTERNAL_SERVER_ERROR;
    let upstream = app
        .model_http
        .fetch(
            method,
            &format!("{POLLINATIONS_HOST}{path}"),
            headers,
            body.as_ref().map(json_bytes),
        )
        .await
        .map_err(|_| failure)?;
    if !upstream.status().is_success() {
        return Err(failure);
    }
    let bytes = upstream.bytes().await.map_err(|_| failure)?;
    serde_json::from_str(&node_text(&bytes)).map_err(|_| failure)
}

async fn pollinations_voices(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = input(body);
    let model = or(&body, "model", &json!("openai-audio")).clone();
    let models = pollinations_call(&app, Method::GET, "/text/models", HeaderMap::new(), None).await;
    let Ok(Value::Array(models)) = models else {
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    };
    for candidate in models {
        if candidate.is_null() {
            break;
        }
        let aliases = match candidate.get("aliases") {
            _ if candidate["name"] == model => true,
            Some(Value::Array(aliases)) => aliases.contains(&model),
            Some(Value::String(aliases)) => {
                aliases.contains(&storage::string_coercion(Some(&model)))
            }
            Some(aliases) if !aliases.is_null() => break,
            _ => false,
        };
        if aliases {
            if candidate["voices"].is_array() {
                return Json(candidate["voices"].clone()).into_response();
            }
            break;
        }
    }
    status(StatusCode::INTERNAL_SERVER_ERROR)
}

async fn pollinations_generate(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = input(body);
    let failure = || status(StatusCode::INTERNAL_SERVER_ERROR);
    let key = match secret(&app, "api_key_pollinations").await {
        Ok(Some(key)) if !key.is_empty() => key,
        Ok(_) => return status(StatusCode::BAD_REQUEST),
        Err(_) => return failure(),
    };
    let Ok(headers) = json_request(&key) else {
        return failure();
    };
    let mut seed = [0u8; 4];
    if SystemRandom::new().fill(&mut seed).is_err() {
        return failure();
    }
    let mut message = json!({"role": "user"});
    if let Some(text) = body.get("text") {
        message["content"] = text.clone();
    }
    let request = json!({
        "model": or(&body, "model", &json!("openai-audio")),
        "stream": false,
        "modalities": ["text", "audio"],
        "seed": u32::from_ne_bytes(seed),
        "audio": {"format": "mp3", "voice": or(&body, "voice", &json!("alloy"))},
        "messages": [message],
    });
    let Ok(result) = pollinations_call(
        &app,
        Method::POST,
        "/v1/chat/completions",
        headers,
        Some(request),
    )
    .await
    else {
        return failure();
    };
    let data = &result["choices"][0]["message"]["audio"]["data"];
    if !storage::truthy(data) {
        return failure();
    }
    match buffer_from(data) {
        Ok(bytes) => audio(bytes, "audio/mpeg"),
        Err(_) => failure(),
    }
}
