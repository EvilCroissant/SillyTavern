use std::{sync::LazyLock, time::Duration};

use axum::{
    Json, Router,
    http::{HeaderValue, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::{
    AppState,
    accounts::Profile,
    catalog, files,
    model_compat::{json_bytes, parse_failure, status},
    model_http::FetchError,
    storage,
};

use super::super::copy_as;
use super::{MediaEndpoint, media_endpoint, safety};

pub(in crate::chat_completion) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/google/list-voices",
            post(crate::translate::list_voices),
        )
        .route(
            "/api/google/generate-voice",
            post(crate::translate::generate_voice),
        )
        .route("/api/google/list-native-voices", post(native_voices))
        .route("/api/google/generate-native-tts", post(native_tts))
        .route("/api/google/generate-image", post(generate_image))
        .route("/api/google/generate-video", post(generate_video))
}

async fn native_voices() -> Json<Value> {
    let voices = [
        ("Zephyr", "Bright"), ("Puck", "Upbeat"), ("Charon", "Informative"),
        ("Kore", "Firm"), ("Fenrir", "Excitable"), ("Leda", "Youthful"),
        ("Orus", "Firm"), ("Aoede", "Breezy"), ("Callirhoe", "Easy-going"),
        ("Autonoe", "Bright"), ("Enceladus", "Breathy"), ("Iapetus", "Clear"),
        ("Umbriel", "Easy-going"), ("Algieba", "Smooth"), ("Despina", "Smooth"),
        ("Erinome", "Clear"), ("Algenib", "Gravelly"), ("Rasalgethi", "Informative"),
        ("Laomedeia", "Upbeat"), ("Achernar", "Soft"), ("Alnilam", "Firm"),
        ("Schedar", "Even"), ("Gacrux", "Mature"), ("Pulcherrima", "Forward"),
        ("Achird", "Friendly"), ("Zubenelgenubi", "Casual"), ("Vindemiatrix", "Gentle"),
        ("Sadachbia", "Lively"), ("Sadaltager", "Knowledgeable"), ("Sulafat", "Warm"),
    ].map(|(name, description)| json!({"name": name, "voice_id": name, "lang": "en-US", "description": description}));
    Json(json!({"voices": voices}))
}

async fn native_tts(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    speech(&app, &body).await.unwrap_or_else(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "Internal server error during TTS generation"})),
        )
            .into_response()
    })
}

async fn speech(app: &AppState, body: &Value) -> Result<Response, FetchError> {
    let direct = body["api"] != "vertexai" && !storage::truthy(&body["reverse_proxy"]);
    let model = match (direct, body["model"].as_str().unwrap_or_default()) {
        (true, "" | "gemini-2.5-flash-preview-tts" | "gemini-3.1-flash-tts-preview") => {
            "gemini-3.8-flash-lite-tts"
        }
        (true, "gemini-2.5-pro-preview-tts") => "gemini-3.8-flash-tts",
        (false, "") => "gemini-3.1-flash-tts-preview",
        (_, model) => model,
    };
    let endpoint = media_endpoint(app, body, model, "generateContent").await?;
    let mut text = Map::new();
    copy_as(&mut text, "text", body, "text");
    let mut voice = Map::new();
    copy_as(&mut voice, "voiceName", body, "voice");
    let mut request = json!({
        "contents": [{"role": "user", "parts": [text]}],
        "generationConfig": {
            "responseModalities": ["AUDIO"],
            "speechConfig": {"voiceConfig": {"prebuiltVoiceConfig": voice}},
        },
    });
    if !direct {
        request["safetySettings"] = Value::Array(safety(body["api"] == "vertexai"));
    }
    let result = post_request(app, &endpoint, &request).await?;
    let code = result.status();
    let reply: Value = result.json().await.map_err(parse_failure)?;
    if !code.is_success() {
        if reply.is_null() {
            return Err(FetchError::unknown("Invalid Google TTS error"));
        }
        let message = reply
            .pointer("/error/message")
            .filter(|message| storage::truthy(message))
            .cloned()
            .unwrap_or_else(|| json!("TTS generation failed."));
        return Ok((code, Json(json!({"error": message}))).into_response());
    }
    let audio = &reply["candidates"][0]["content"]["parts"][0]["inlineData"];
    if !storage::truthy(&audio["data"]) {
        return Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "No audio data found in response"})),
        )
            .into_response());
    }
    let data = audio["data"]
        .as_str()
        .ok_or_else(|| FetchError::unknown("Invalid Google audio data"))?;
    let bytes = files::decode_base64(data).map_err(|error| FetchError::unknown(error.1))?;
    let mime = audio
        .get("mimeType")
        .filter(|mime| storage::truthy(mime))
        .map(Value::as_str)
        .unwrap_or(Some("application/octet-stream"))
        .ok_or_else(|| FetchError::unknown("Invalid Google audio MIME type"))?;
    if mime.to_ascii_lowercase().contains("audio/l16") {
        static RATE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"rate=([0-9]+)").unwrap());
        let sample_rate = RATE
            .captures(mime)
            .map(|captures| captures[1].parse::<u32>())
            .transpose()
            .map_err(|error| FetchError::unknown(error.to_string()))?
            .unwrap_or(24_000);
        return Ok((
            [(header::CONTENT_TYPE, "audio/wav")],
            into_wav(bytes, sample_rate)?,
        )
            .into_response());
    }
    let mime =
        HeaderValue::from_str(mime).map_err(|error| FetchError::unknown(error.to_string()))?;
    Ok(([(header::CONTENT_TYPE, mime)], bytes).into_response())
}

fn into_wav(pcm: Vec<u8>, rate: u32) -> Result<Vec<u8>, FetchError> {
    let size = u32::try_from(pcm.len())
        .ok()
        .filter(|size| *size <= u32::MAX - 36)
        .ok_or_else(|| FetchError::unknown("Google audio is too large for WAV"))?;
    let byte_rate = rate
        .checked_mul(2)
        .ok_or_else(|| FetchError::unknown("Invalid Google audio sample rate"))?;
    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend(b"RIFF");
    wav.extend((36 + size).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16_u32.to_le_bytes());
    wav.extend(1_u16.to_le_bytes());
    wav.extend(1_u16.to_le_bytes());
    wav.extend(rate.to_le_bytes());
    wav.extend(byte_rate.to_le_bytes());
    wav.extend(2_u16.to_le_bytes());
    wav.extend(16_u16.to_le_bytes());
    wav.extend(b"data");
    wav.extend(size.to_le_bytes());
    wav.extend(pcm);
    Ok(wav)
}

async fn generate_image(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    image(&app, &body)
        .await
        .unwrap_or_else(|_| status(StatusCode::INTERNAL_SERVER_ERROR))
}

async fn image(app: &AppState, body: &Value) -> Result<Response, FetchError> {
    let model = match body.get("model").filter(|model| storage::truthy(model)) {
        Some(Value::String(model)) => model,
        Some(_) => return Err(FetchError::unknown("Invalid Google image model")),
        None => "imagen-3.0-generate-002",
    };
    let endpoint = media_endpoint(app, body, model, "predict").await?;
    let vertex = endpoint.studio_base.is_none();
    let deprecated = model.starts_with("imagegeneration");
    let prompt = body
        .get("prompt")
        .filter(|prompt| storage::truthy(prompt))
        .cloned()
        .unwrap_or_else(|| json!(""));
    let mut parameters = json!({
        "sampleCount": 1,
        "aspectRatio": text_or(body, "aspect_ratio", "1:1"),
        "outputOptions": {"mimeType": "image/jpeg", "compressionQuality": 100},
    });
    if vertex {
        parameters["seed"] = seed(body);
        parameters["enhancePrompt"] = json!(storage::truthy(&body["enhance"]));
        if let Some(negative) = body
            .get("negative_prompt")
            .filter(|value| storage::truthy(value))
        {
            parameters["negativePrompt"] = negative.clone();
        }
        parameters["language"] = json!("auto");
        parameters["addWatermark"] = json!(false);
    }
    if !deprecated {
        let person = catalog::config_json(
            &app.config,
            "gemini.image.personGeneration",
            json!("allow_adult"),
        );
        if storage::truthy(&person) {
            parameters["personGeneration"] = person;
        }
        parameters["safetySetting"] = json!(if vertex {
            "block_only_high"
        } else {
            "block_low_and_above"
        });
    }
    let request = json!({"instances": [{"prompt": prompt}], "parameters": parameters});
    let reply = post_request(app, &endpoint, &request).await?;
    if !reply.status().is_success() {
        return Ok(failure("Image generation request failed"));
    }
    let reply: Value = reply.json().await.map_err(parse_failure)?;
    let data = &reply["predictions"][0]["bytesBase64Encoded"];
    if !storage::truthy(data) {
        return Ok(failure("No image data found in response"));
    }
    Ok(Json(json!({"image": data})).into_response())
}

async fn generate_video(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    video(&app, &body)
        .await
        .unwrap_or_else(|_| status(StatusCode::INTERNAL_SERVER_ERROR))
}

async fn video(app: &AppState, body: &Value) -> Result<Response, FetchError> {
    let model = text_or(body, "model", "veo-3.1-generate-preview");
    let endpoint = media_endpoint(app, body, &model, "predictLongRunning").await?;
    let veo3 = model.contains("veo-3");
    let seconds = body
        .get("seconds")
        .filter(|value| storage::truthy(value))
        .map_or(6.0, |value| storage::number_coercion(Some(value)));
    let mut parameters = json!({
        "negativePrompt": text_or(body, "negative_prompt", ""),
        "durationSeconds": seconds.clamp(if veo3 { 4.0 } else { 5.0 }, 8.0),
        "aspectRatio": text_or(body, "aspect_ratio", "16:9"),
        "personGeneration": "allow_all",
    });
    if veo3 {
        parameters["seed"] = seed(body);
    }
    let request =
        json!({"instances": [{"prompt": text_or(body, "prompt", "")}], "parameters": parameters});
    let reply = post_request(app, &endpoint, &request).await?;
    if !reply.status().is_success() {
        return Ok(failure("Video generation request failed"));
    }
    let reply: Value = reply.json().await.map_err(parse_failure)?;
    let job = &reply["name"];
    if !storage::truthy(job) {
        return Ok(failure("No video job name found in response"));
    }
    for attempt in 0..30 {
        tokio::time::sleep(Duration::from_secs(5 + attempt)).await;
        let reply = poll_video(app, body, &model, &endpoint, job).await?;
        if !reply.status().is_success() {
            return Ok(failure("Video job status request failed"));
        }
        let reply: Value = reply.json().await.map_err(parse_failure)?;
        if storage::truthy(&reply["done"]) {
            return video_result(app, &endpoint, &reply).await;
        }
    }
    Ok(failure("Video generation timed out"))
}

async fn poll_video(
    app: &AppState,
    body: &Value,
    model: &str,
    endpoint: &MediaEndpoint,
    job: &Value,
) -> Result<reqwest::Response, FetchError> {
    if let Some(base) = &endpoint.studio_base {
        let job = job
            .as_str()
            .ok_or_else(|| FetchError::unknown("Invalid Google operation name"))?;
        let url = operation_url(base, job);
        app.model_http
            .fetch(Method::GET, &url, endpoint.headers.clone(), None)
            .await
    } else {
        let poll = media_endpoint(app, body, model, "fetchPredictOperation").await?;
        post_request(app, &poll, &json!({"operationName": job})).await
    }
}

fn operation_url(base: &str, job: &str) -> String {
    static SLASH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/([?&]|#[^!])").unwrap());
    let job = job.trim_start_matches('/');
    let mut url = format!(
        "{}/{}",
        base.trim_end_matches('/'),
        job.trim_end_matches('/')
    );
    if job.ends_with('/') {
        url.push('/');
    }
    let url = SLASH.replace_all(&url, "$1");
    url.split_once('?').map_or_else(
        || url.to_string(),
        |(path, query)| format!("{path}?{}", query.replace('?', "&")),
    )
}

async fn video_result(
    app: &AppState,
    endpoint: &MediaEndpoint,
    reply: &Value,
) -> Result<Response, FetchError> {
    if endpoint.studio_base.is_none() {
        let data = &reply["response"]["videos"][0]["bytesBase64Encoded"];
        if !storage::truthy(data) {
            return Ok(failure("No video data found in response"));
        }
        return Ok(Json(json!({"video": data})).into_response());
    }
    let uri = &reply["response"]["generateVideoResponse"]["generatedSamples"][0]["video"]["uri"];
    if !storage::truthy(uri) {
        return Ok(failure("No video URI found in response"));
    }
    let uri = storage::string_coercion(Some(uri));
    let reply = app
        .model_http
        .fetch(Method::GET, &uri, endpoint.headers.clone(), None)
        .await?;
    if !reply.status().is_success() {
        return Ok(failure("Video fetch request failed"));
    }
    let bytes = reply.bytes().await.map_err(parse_failure)?;
    Ok(Json(json!({"video": STANDARD.encode(bytes)})).into_response())
}

async fn post_request(
    app: &AppState,
    endpoint: &MediaEndpoint,
    body: &Value,
) -> Result<reqwest::Response, FetchError> {
    app.model_http
        .fetch(
            Method::POST,
            &endpoint.url,
            endpoint.headers.clone(),
            Some(json_bytes(body)),
        )
        .await
}

fn seed(body: &Value) -> Value {
    body.get("seed")
        .filter(|value| !value.is_null())
        .map_or_else(
            || json!((uuid::Uuid::new_v4().as_u128() % 1_000_000) as u64),
            |value| json!(storage::number_coercion(Some(value))),
        )
}

fn text_or(body: &Value, field: &str, default: &str) -> String {
    body.get(field)
        .filter(|value| storage::truthy(value))
        .map_or_else(
            || default.to_owned(),
            |value| storage::string_coercion(Some(value)),
        )
}

fn failure(message: &'static str) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, Html(message)).into_response()
}
