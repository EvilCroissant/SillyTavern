use std::{path::Path, sync::LazyLock, time::Duration};

use axum::{
    Json, Router,
    body::Bytes,
    extract::ConnectInfo,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use regex::Regex;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use url::Url;
use uuid::Uuid;

use crate::{
    AppState,
    accounts::Profile,
    model_compat::{encode_uri_component, headers, json_bytes, select_fields, status},
    network::ConnectionInfo,
    secrets, storage,
};

const POLLINATIONS: &str = "https://gen.pollinations.ai/image";
const TOGETHER: &str = "https://api.together.xyz";
const WORKERS: &str = "https://api.cloudflare.com/client/v4/accounts";
const ZAI: &str = "https://api.z.ai/api/paas/v4";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/sd/pollinations/models", post(pollinations_models))
        .route("/api/sd/pollinations/generate", post(pollinations_generate))
        .route("/api/sd/together/models", post(together_models))
        .route("/api/sd/together/generate", post(together_generate))
        .route("/api/sd/workersai/models", post(workers_models))
        .route("/api/sd/workersai/generate", post(workers_generate))
        .route("/api/sd/xai/generate", post(xai_generate))
        .route("/api/sd/zai/generate", post(zai_generate))
        .route("/api/sd/zai/generate-video", post(zai_video))
        .route("/api/openrouter/image/generate", post(openrouter_generate))
}

enum GenerationError {
    Status(StatusCode),
    Text(String),
    Json(&'static str),
}

impl IntoResponse for GenerationError {
    fn into_response(self) -> Response {
        match self {
            Self::Status(code) => status(code),
            Self::Text(text) => (StatusCode::INTERNAL_SERVER_ERROR, Html(text)).into_response(),
            Self::Json(error) => {
                (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response()
            }
        }
    }
}

type Generation<T = Json<Value>> = Result<T, GenerationError>;
const INTERNAL: GenerationError = GenerationError::Status(StatusCode::INTERNAL_SERVER_ERROR);
const BAD_REQUEST: GenerationError = GenerationError::Status(StatusCode::BAD_REQUEST);

async fn token(app: &AppState, name: &'static str) -> Generation<Option<String>> {
    let app = app.clone();
    storage::blocking(move || secrets::active_secret(&app, name, None))
        .await
        .map(|token| token.filter(|token| !token.is_empty()))
        .map_err(|_| INTERNAL)
}

fn authorization(token: &str, media: &'static str) -> Generation<HeaderMap> {
    let mut headers = headers(media);
    let mut value = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| INTERNAL)?;
    value.set_sensitive(true);
    headers.insert(header::AUTHORIZATION, value);
    Ok(headers)
}

async fn credentials(
    app: &AppState,
    name: &'static str,
    media: &'static str,
) -> Generation<HeaderMap> {
    let token = token(app, name).await?.ok_or(BAD_REQUEST)?;
    authorization(&token, media)
}

async fn fetch(
    app: &AppState,
    method: Method,
    url: &str,
    headers: HeaderMap,
    body: Option<Bytes>,
) -> Generation<reqwest::Response> {
    app.model_http
        .fetch(method, url, headers, body)
        .await
        .map_err(|_| INTERNAL)
}

fn successful(response: reqwest::Response) -> Generation<reqwest::Response> {
    if response.status().is_success() {
        Ok(response)
    } else {
        Err(INTERNAL)
    }
}

async fn successful_or_text(response: reqwest::Response) -> Generation<reqwest::Response> {
    if response.status().is_success() {
        return Ok(response);
    }
    let bytes = response.bytes().await.map_err(|_| INTERNAL)?;
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    Err(GenerationError::Text(
        String::from_utf8_lossy(bytes).into_owned(),
    ))
}

async fn read_json(response: reqwest::Response) -> Generation<Value> {
    let bytes = response.bytes().await.map_err(|_| INTERNAL)?;
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    serde_json::from_str(&String::from_utf8_lossy(bytes)).map_err(|_| INTERNAL)
}

async fn encoded(response: reqwest::Response) -> Generation<String> {
    Ok(STANDARD.encode(response.bytes().await.map_err(|_| INTERNAL)?))
}

fn model_choices(data: &Value, value: &str, label: &str, images_only: bool) -> Generation {
    let mut choices = Vec::new();
    for model in data.as_array().ok_or(INTERNAL)? {
        if model.is_null() {
            return Err(INTERNAL);
        }
        if images_only && model["type"] != "image" {
            continue;
        }
        let mut choice = Map::new();
        if let Some(id) = model.get(value) {
            choice.insert("value".into(), id.clone());
        }
        if let Some(name) = model.get(label) {
            choice.insert("text".into(), name.clone());
        }
        choices.push(Value::Object(choice));
    }
    Ok(Json(Value::Array(choices)))
}

fn body_or_empty(body: Option<Json<Value>>) -> Value {
    body.map_or_else(|| json!({}), |Json(value)| value)
}

fn js_number(value: Option<&Value>) -> f64 {
    if let Some(Value::String(text)) = value {
        let text = text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        for (prefix, radix) in [("0x", 16), ("0b", 2), ("0o", 8)] {
            if text
                .get(..2)
                .is_some_and(|first| first.eq_ignore_ascii_case(prefix))
            {
                return u64::from_str_radix(&text[2..], radix)
                    .map_or(f64::NAN, |number| number as f64);
            }
        }
        return storage::number_coercion(Some(&Value::String(text.into())));
    }
    storage::number_coercion(value)
}

fn seed_or_random(seed: Option<&Value>) -> Value {
    if js_number(seed) >= 0.0
        && let Some(seed) = seed
    {
        return seed.clone();
    }
    // UUID version and variant bits are outside its first four random bytes.
    let bytes = Uuid::new_v4().into_bytes();
    let (random, _) = bytes.split_at(4);
    let random = u32::from_be_bytes(random.try_into().expect("four bytes"));
    json!((u64::from(random) * 10_000_000) >> 32)
}

fn mime_extension(mime: &str, fallback: &'static str) -> &'static str {
    let mime = mime.split(';').next().unwrap_or_default().trim();
    match mime.to_ascii_lowercase().as_str() {
        "image/jpeg" => "jpg",
        "image/tiff" => "tif",
        "image/svg+xml" => "svg",
        "image/x-icon" | "image/vnd.microsoft.icon" => "ico",
        "application/octet-stream" => "bin",
        mime => mime_guess::get_mime_extensions_str(mime)
            .and_then(|extensions| extensions.first().copied())
            .unwrap_or(fallback),
    }
}

fn data_url(value: &str) -> Option<(&str, &str)> {
    static DATA_URL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^data:([^\r\n\u{2028}\u{2029}]+);base64,([^\r\n\u{2028}\u{2029}]+)$")
            .expect("static data URL pattern")
    });
    let captures = DATA_URL.captures(value)?;
    Some((captures.get(1)?.as_str(), captures.get(2)?.as_str()))
}

async fn pollinations_models(Profile(app): Profile) -> Generation {
    let response = fetch(
        &app,
        Method::GET,
        &format!("{POLLINATIONS}/models"),
        HeaderMap::new(),
        None,
    )
    .await?;
    model_choices(
        &read_json(successful(response)?).await?,
        "name",
        "name",
        false,
    )
}

async fn pollinations_generate(Profile(app): Profile, body: Option<Json<Value>>) -> Generation {
    let headers = credentials(&app, "api_key_pollinations", "").await?;
    let body = body_or_empty(body);
    let prompt = encode_uri_component(&storage::string_coercion(body.get("prompt")));
    let mut url = Url::parse(&format!("{POLLINATIONS}/{prompt}")).map_err(|_| INTERNAL)?;
    let seed = seed_or_random(body.get("seed"));
    {
        let mut parameters = url.query_pairs_mut();
        for (name, value) in [
            ("model", storage::string_coercion(body.get("model"))),
            (
                "negative_prompt",
                storage::string_coercion(body.get("negative_prompt")),
            ),
            ("seed", storage::string_coercion(Some(&seed))),
            (
                "width",
                body.get("width")
                    .filter(|value| !value.is_null())
                    .map_or_else(
                        || "1024".into(),
                        |value| storage::string_coercion(Some(value)),
                    ),
            ),
            (
                "height",
                body.get("height")
                    .filter(|value| !value.is_null())
                    .map_or_else(
                        || "1024".into(),
                        |value| storage::string_coercion(Some(value)),
                    ),
            ),
        ] {
            parameters.append_pair(name, &value);
        }
        if storage::truthy(&body["enhance"]) {
            parameters.append_pair("enhance", "true");
        }
    }
    let response = successful(fetch(&app, Method::GET, url.as_str(), headers, None).await?)?;
    let format = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map_or("jpg", |mime| mime_extension(mime, "jpg"));
    Ok(Json(
        json!({ "image": encoded(response).await?, "format": format }),
    ))
}

async fn together_models(Profile(app): Profile) -> Generation {
    let headers = credentials(&app, "api_key_togetherai", "").await?;
    let response = fetch(
        &app,
        Method::GET,
        &format!("{TOGETHER}/api/models"),
        headers,
        None,
    )
    .await?;
    model_choices(
        &read_json(successful(response)?).await?,
        "id",
        "display_name",
        true,
    )
}

async fn together_generate(Profile(app): Profile, body: Option<Json<Value>>) -> Generation {
    let headers = credentials(&app, "api_key_togetherai", "application/json").await?;
    let body = body_or_empty(body);
    let mut payload = select_fields(
        &body,
        &[
            "prompt",
            "negative_prompt",
            "height",
            "width",
            "model",
            "steps",
        ],
    );
    payload.insert("n".into(), json!(1));
    payload.insert("seed".into(), seed_or_random(body.get("seed")));
    let response = fetch(
        &app,
        Method::POST,
        &format!("{TOGETHER}/v1/images/generations"),
        headers,
        Some(json_bytes(&Value::Object(payload))),
    )
    .await?;
    let data = read_json(successful(response)?).await?;
    let choice = &data["data"][0];
    let image = if storage::truthy(&choice["b64_json"]) {
        choice["b64_json"].clone()
    } else {
        let url = storage::string_coercion(choice.get("url"));
        json!(encoded(fetch(&app, Method::GET, &url, HeaderMap::new(), None).await?).await?)
    };
    Ok(Json(json!({ "format": "jpg", "data": image })))
}

fn required_parameter(body: &Value, name: &str) -> Generation<String> {
    let value = body
        .get(name)
        .filter(|value| storage::truthy(value))
        .ok_or(BAD_REQUEST)?;
    let text = storage::string_coercion(Some(value));
    let text = text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    if text.is_empty() {
        return Err(BAD_REQUEST);
    }
    Ok(text.to_owned())
}

async fn workers_models(Profile(app): Profile, body: Option<Json<Value>>) -> Generation {
    let headers = credentials(&app, "api_key_workers_ai", "").await?;
    let account = encode_uri_component(&required_parameter(&body_or_empty(body), "account_id")?);
    let url = format!("{WORKERS}/{account}/ai/models/search?task=Text-to-Image&per_page=1000");
    let response = fetch(&app, Method::GET, &url, headers, None).await?;
    let data = read_json(successful(response)?).await?;
    if !storage::truthy(&data["success"]) {
        return Err(INTERNAL);
    }
    model_choices(&data["result"], "name", "name", false)
}

enum WorkerField<'a> {
    Input(&'a Value),
    Number(f64),
}

impl WorkerField<'_> {
    fn into_json(self) -> Value {
        match self {
            Self::Input(value) => value.clone(),
            Self::Number(value) => json!(value),
        }
    }

    fn form_value(&self) -> String {
        match self {
            Self::Input(value) => storage::string_coercion(Some(value)),
            Self::Number(value) if value.is_nan() => "NaN".to_owned(),
            Self::Number(value) if *value == f64::INFINITY => "Infinity".to_owned(),
            Self::Number(value) if *value == f64::NEG_INFINITY => "-Infinity".to_owned(),
            Self::Number(value) => storage::string_coercion(Some(&json!(value))),
        }
    }
}

fn workers_parameters(body: &Value) -> Vec<(&'static str, WorkerField<'_>)> {
    let mut fields = Vec::new();
    if let Some(prompt) = body.get("prompt") {
        fields.push(("prompt", WorkerField::Input(prompt)));
    }
    if storage::truthy(&body["negative_prompt"]) {
        fields.push((
            "negative_prompt",
            WorkerField::Input(&body["negative_prompt"]),
        ));
    }
    for (input, output) in [
        ("width", "width"),
        ("height", "height"),
        ("steps", "num_steps"),
        ("scale", "guidance"),
    ] {
        if storage::truthy(&body[input]) {
            fields.push((output, WorkerField::Number(js_number(body.get(input)))));
        }
    }
    let seed = js_number(body.get("seed"));
    if seed >= 0.0 {
        fields.push(("seed", WorkerField::Number(seed)));
    }
    fields
}

fn multipart(fields: &[(&str, WorkerField<'_>)]) -> (String, Bytes) {
    use std::fmt::Write as _;
    let boundary = Uuid::new_v4().simple();
    let mut body = String::new();
    for (key, value) in fields {
        // The values are normalized by the browser FormData serializer.
        let value = value
            .form_value()
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\n', "\r\n");
        write!(
            body,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{key}\"\r\n\r\n{value}\r\n"
        )
        .expect("write to a string");
    }
    write!(body, "--{boundary}--").expect("write to a string");
    (
        format!("multipart/form-data; boundary={boundary}"),
        Bytes::from(body),
    )
}

async fn workers_generate(Profile(app): Profile, body: Option<Json<Value>>) -> Generation {
    let mut headers = credentials(&app, "api_key_workers_ai", "").await?;
    let body = body_or_empty(body);
    let account = encode_uri_component(&required_parameter(&body, "account_id")?);
    let model = required_parameter(&body, "model")?;
    let fields = workers_parameters(&body);
    let payload = if model.contains("flux-2") {
        let (media, bytes) = multipart(&fields);
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(&media).map_err(|_| INTERNAL)?,
        );
        bytes
    } else {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        let fields = fields
            .into_iter()
            .map(|(key, value)| (key.into(), value.into_json()))
            .collect();
        json_bytes(&Value::Object(fields))
    };

    let url = format!("{WORKERS}/{account}/ai/run/{model}");
    let response =
        successful_or_text(fetch(&app, Method::POST, &url, headers, Some(payload)).await?).await?;
    let json_reply = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("application/json"));
    let image = if json_reply {
        let data = read_json(response).await?;
        data["result"]["image"]
            .as_ref_truthy()
            .or_else(|| data["image"].as_ref_truthy())
            .cloned()
            .ok_or(INTERNAL)?
    } else {
        json!(encoded(response).await?)
    };
    Ok(Json(json!({ "format": "png", "image": image })))
}

async fn xai_generate(Profile(app): Profile, body: Option<Json<Value>>) -> Generation {
    let headers = credentials(&app, "api_key_xai", "application/json").await?;
    let mut payload = select_fields(
        &body_or_empty(body),
        &["prompt", "model", "aspect_ratio", "resolution"],
    );
    payload.insert("response_format".into(), json!("b64_json"));
    let response = fetch(
        &app,
        Method::POST,
        "https://api.x.ai/v1/images/generations",
        headers,
        Some(json_bytes(&Value::Object(payload))),
    )
    .await?;
    let data = read_json(successful(response)?).await?;
    let value = data["data"][0]["b64_json"]
        .as_ref_truthy()
        .ok_or(INTERNAL)?;
    let image = storage::string_coercion(Some(value));
    let (mime, image) = data_url(&image).unwrap_or(("image/jpeg", &image));
    Ok(Json(
        json!({ "image": image, "format": mime_extension(mime, "jpg") }),
    ))
}

async fn zai_generate(Profile(app): Profile, body: Option<Json<Value>>) -> Generation {
    let headers = credentials(&app, "api_key_zai", "application/json").await?;
    let payload = select_fields(
        &body_or_empty(body),
        &["prompt", "model", "quality", "size"],
    );
    let response = fetch(
        &app,
        Method::POST,
        &format!("{ZAI}/images/generations"),
        headers,
        Some(json_bytes(&Value::Object(payload))),
    )
    .await?;
    let data = read_json(successful(response)?).await?;
    let raw = storage::string_coercion(data["data"][0].get("url"));
    let url = Url::parse(&raw).map_err(|_| INTERNAL)?;
    if !url
        .host_str()
        .is_some_and(|host| host.ends_with(".z.ai") || host.ends_with(".ufileos.com"))
    {
        return Err(INTERNAL);
    }
    for _ in 0..5 {
        let response = fetch(&app, Method::GET, url.as_str(), HeaderMap::new(), None).await?;
        if response.status() == StatusCode::NOT_FOUND {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        let format = Path::new(url.path().trim_end_matches('/'))
            .extension()
            .and_then(|ext| ext.to_str())
            .filter(|ext| !ext.is_empty())
            .map_or_else(|| "png".to_owned(), str::to_ascii_lowercase);
        return Ok(Json(
            json!({ "image": encoded(successful(response)?).await?, "format": format }),
        ));
    }
    Err(INTERNAL)
}

async fn zai_video(
    Profile(app): Profile,
    ConnectInfo(connection): ConnectInfo<ConnectionInfo>,
    body: Option<Json<Value>>,
) -> Generation {
    let (close, disconnected) = watch::channel(false);
    connection.replace_close_handler(move || {
        close.send_replace(true);
    });
    let body = body_or_empty(body);
    // Express finishes the current polling iteration after the socket closes.
    tokio::spawn(zai_video_job(app, body, disconnected))
        .await
        .map_err(|_| INTERNAL)?
}

async fn zai_video_job(
    app: AppState,
    body: Value,
    mut disconnected: watch::Receiver<bool>,
) -> Generation {
    let auth = credentials(&app, "api_key_zai", "").await?;
    let mut headers = auth.clone();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let payload = select_fields(
        &body,
        &["prompt", "model", "quality", "size", "aspect_ratio"],
    );
    let creation = async {
        let response = fetch(
            &app,
            Method::POST,
            &format!("{ZAI}/videos/generations"),
            headers,
            Some(json_bytes(&Value::Object(payload))),
        )
        .await?;
        read_json(successful(response)?).await
    };
    let data = tokio::select! {
        biased;
        _ = disconnected.wait_for(|closed| *closed) => return Err(INTERNAL),
        data = creation => data?,
    };

    for attempt in 0..30 {
        if *disconnected.borrow() {
            return Err(GenerationError::Text(
                "Video generation aborted by client".into(),
            ));
        }
        tokio::time::sleep(Duration::from_secs(5 + attempt)).await;
        if data.is_null() {
            return Err(INTERNAL);
        }
        let id = storage::string_coercion(data.get("id"));
        let url = format!("{ZAI}/async-result/{id}");
        let response = fetch(&app, Method::GET, &url, auth.clone(), None).await?;
        let poll = read_json(successful_or_text(response).await?).await?;
        if poll.is_null() {
            return Err(INTERNAL);
        }
        match poll["task_status"].as_str() {
            Some("FAIL") => return Err(GenerationError::Text("Video generation failed".into())),
            Some("SUCCESS") => {
                let video = poll["video_result"][0].get("url").ok_or(INTERNAL)?;
                let url =
                    Url::parse(&storage::string_coercion(Some(video))).map_err(|_| INTERNAL)?;
                let content =
                    fetch(&app, Method::GET, url.as_str(), HeaderMap::new(), None).await?;
                let video = encoded(successful_or_text(content).await?).await?;
                return Ok(Json(json!({ "format": "mp4", "video": video })));
            }
            _ => {}
        }
    }
    Err(INTERNAL)
}

async fn openrouter_generate(Profile(app): Profile, body: Option<Json<Value>>) -> Generation {
    let token = token(&app, "api_key_openrouter")
        .await?
        .ok_or(GenerationError::Json("OpenRouter API key not found"))?;
    let body = body_or_empty(body);
    if !storage::truthy(&body["model"]) || !storage::truthy(&body["prompt"]) {
        return Err(GenerationError::Json("Model and prompt are required"));
    }
    let mut headers = authorization(&token, "application/json")?;
    headers.insert(
        "http-referer",
        HeaderValue::from_static("https://sillytavern.app"),
    );
    headers.insert("x-title", HeaderValue::from_static("SillyTavern"));
    let ratio = body["aspect_ratio"]
        .as_ref_truthy()
        .cloned()
        .unwrap_or_else(|| json!("1:1"));
    let payload = json!({
        "model": body["model"],
        "messages": [{"role": "user", "content": body["prompt"]}],
        "modalities": ["image"],
        "image_config": { "aspect_ratio": ratio },
    });
    let response = fetch(
        &app,
        Method::POST,
        "https://openrouter.ai/api/v1/chat/completions",
        headers,
        Some(json_bytes(&payload)),
    )
    .await?;
    let data = read_json(successful(response)?).await?;
    let url = data["choices"][0]["message"]["images"][0]["image_url"]["url"]
        .as_ref_truthy()
        .ok_or(INTERNAL)?;
    let url = storage::string_coercion(Some(url));
    let (mime, image) = data_url(&url).ok_or(INTERNAL)?;
    Ok(Json(
        json!({ "format": mime_extension(mime, "png"), "image": image }),
    ))
}

trait TruthyValue {
    fn as_ref_truthy(&self) -> Option<&Self>;
}

impl TruthyValue for Value {
    fn as_ref_truthy(&self) -> Option<&Self> {
        storage::truthy(self).then_some(self)
    }
}
