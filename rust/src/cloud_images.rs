use std::{future, io::Write as _, time::Duration};

use axum::{
    Json, Router,
    body::Bytes,
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{
    AppState,
    accounts::Profile,
    model_compat::{headers, json_bytes, select_fields, status},
    secrets, storage,
};

const AIML: &str = "https://api.aimlapi.com/v1";
const BFL: &str = "https://api.bfl.ai/v1";
const HUGGING_FACE: &str = "https://api-inference.huggingface.co/models";
const STABILITY: &str = "https://api.stability.ai/v2beta/stable-image/generate";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/sd/aimlapi/models", post(aiml_models))
        .route("/api/sd/aimlapi/generate-image", post(aiml_generate))
        .route("/api/sd/bfl/generate", post(bfl_generate))
        .route("/api/sd/huggingface/generate", post(hugging_face_generate))
        .route("/api/sd/nanogpt/generate", post(nano_generate))
        .route("/api/sd/minimax/generate", post(minimax_generate))
        .route("/api/sd/stability/generate", post(stability_generate))
}

enum ImageError {
    MissingKey,
    Internal,
    Text(String),
}

impl ImageError {
    fn response(self, internal_text: Option<&'static str>) -> Response {
        match self {
            Self::MissingKey => status(StatusCode::BAD_REQUEST),
            Self::Internal => internal_text.map_or_else(
                || status(StatusCode::INTERNAL_SERVER_ERROR),
                |text| (StatusCode::INTERNAL_SERVER_ERROR, Html(text)).into_response(),
            ),
            Self::Text(text) => (StatusCode::INTERNAL_SERVER_ERROR, Html(text)).into_response(),
        }
    }
}

type ImageResult<T> = Result<T, ImageError>;

fn internal(_: impl Sized) -> ImageError {
    ImageError::Internal
}

async fn credentials(app: &AppState, id: &'static str) -> ImageResult<String> {
    let profile = app.clone();
    storage::blocking(move || secrets::active_secret(&profile, id, None))
        .await
        .map_err(internal)?
        .filter(|key| !key.is_empty())
        .ok_or(ImageError::MissingKey)
}

fn authenticated(mut headers: HeaderMap, name: HeaderName, value: &str) -> ImageResult<HeaderMap> {
    let mut value = HeaderValue::from_str(value).map_err(internal)?;
    value.set_sensitive(true);
    headers.insert(name, value);
    Ok(headers)
}

async fn request(
    app: &AppState,
    method: Method,
    url: &str,
    headers: HeaderMap,
    body: Option<Bytes>,
) -> ImageResult<reqwest::Response> {
    app.model_http
        .fetch(method, url, headers, body)
        .await
        .map_err(internal)
}

fn check_status(response: reqwest::Response) -> ImageResult<reqwest::Response> {
    if response.status().is_success() {
        Ok(response)
    } else {
        Err(ImageError::Internal)
    }
}

async fn check_status_with_text(response: reqwest::Response) -> ImageResult<reqwest::Response> {
    if response.status().is_success() {
        return Ok(response);
    }
    let bytes = response.bytes().await.map_err(internal)?;
    let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes));
    Err(ImageError::Text(text.into_owned()))
}

async fn response_json(response: reqwest::Response) -> ImageResult<Value> {
    let bytes = response.bytes().await.map_err(internal)?;
    let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes));
    serde_json::from_str(&text).map_err(internal)
}

async fn encode_image(response: reqwest::Response) -> ImageResult<String> {
    let bytes = response.bytes().await.map_err(internal)?;
    Ok(STANDARD.encode(bytes))
}

async fn download_image(
    app: &AppState,
    destination: &Value,
    require_ok: bool,
) -> ImageResult<Value> {
    let url = storage::string_coercion(Some(destination));
    let response = request(app, Method::GET, &url, HeaderMap::new(), None).await?;
    let response = if require_ok {
        check_status(response)?
    } else {
        response
    };
    Ok(json!(encode_image(response).await?))
}

async fn aiml_models(Profile(app): Profile) -> Response {
    let result: ImageResult<Value> = async {
        let key = credentials(&app, "api_key_aimlapi").await?;
        let headers = authenticated(
            HeaderMap::new(),
            header::AUTHORIZATION,
            &format!("Bearer {key}"),
        )?;
        let response = request(&app, Method::GET, &format!("{AIML}/models"), headers, None).await?;
        let data = response_json(check_status(response)?).await?;
        if data.is_null() {
            return Err(ImageError::Internal);
        }
        let mut models = Vec::new();
        if let Some(items) = data.get("data").filter(|items| storage::truthy(items)) {
            for item in items.as_array().ok_or(ImageError::Internal)? {
                if item.is_null() {
                    return Err(ImageError::Internal);
                }
                if item["type"] != "image"
                    || item["id"] == "triposr"
                    || item["id"] == "flux/dev/image-to-image"
                {
                    continue;
                }
                let mut model = Map::new();
                let id = item.get("id");
                if let Some(id) = id {
                    model.insert("value".into(), id.clone());
                }
                if let Some(name) = item["info"]
                    .get("name")
                    .filter(|name| storage::truthy(name))
                    .or(id)
                {
                    model.insert("text".into(), name.clone());
                }
                models.push(Value::Object(model));
            }
        }
        Ok(json!({"data": models}))
    }
    .await;
    result.map_or_else(
        |error| error.response(None),
        |body| Json(body).into_response(),
    )
}

async fn aiml_generate(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let result: ImageResult<Value> = async {
        let key = credentials(&app, "api_key_aimlapi").await?;
        let mut headers = authenticated(
            headers("application/json"),
            header::AUTHORIZATION,
            &format!("Bearer {key}"),
        )?;
        headers.insert(
            "http-referer",
            HeaderValue::from_static("https://sillytavern.app"),
        );
        headers.insert("x-title", HeaderValue::from_static("SillyTavern"));
        let body = body.map_or_else(|| json!({}), |Json(value)| value);
        let response = request(
            &app,
            Method::POST,
            &format!("{AIML}/images/generations"),
            headers,
            Some(json_bytes(&body)),
        )
        .await?;
        let data = response_json(check_status_with_text(response).await?).await?;
        if data.is_null() {
            return Err(ImageError::Internal);
        }
        let image = if data["images"].is_array() {
            &data["images"][0]
        } else {
            &data["data"][0]
        };
        if !storage::truthy(image) {
            return Err(ImageError::Text("No image returned".into()));
        }
        let encoded = [&image["b64_json"], &image["base64"]]
            .into_iter()
            .find(|value| storage::truthy(value));
        let value = if let Some(encoded) = encoded {
            encoded.clone()
        } else if storage::truthy(&image["url"]) {
            download_image(&app, &image["url"], true).await?
        } else {
            return Err(ImageError::Internal);
        };
        Ok(json!({"format": "png", "data": value}))
    }
    .await;
    result.map_or_else(
        |error| error.response(Some("Internal error")),
        |body| Json(body).into_response(),
    )
}

async fn minimax_generate(Profile(app): Profile, Json(body): Json<Value>) -> Response {
    let result = async {
        let key = credentials(&app, "api_key_minimax").await?;
        let headers = authenticated(
            headers("application/json"),
            header::AUTHORIZATION,
            &format!("Bearer {key}"),
        )?;
        let mut payload = Value::Object(select_fields(&body, &["model", "prompt", "aspect_ratio"]));
        payload["response_format"] = json!("base64");
        payload["n"] = json!(1);
        payload["prompt_optimizer"] = json!(storage::truthy(&body["prompt_optimizer"]));
        if body["seed"]
            .as_f64()
            .is_some_and(|n| n >= 0. && n.fract() == 0.)
        {
            payload["seed"] = body["seed"].clone();
        }
        if body["model"] == "image-01-live" && storage::truthy(&body["style_type"]) {
            payload["style"] = json!({"style_type":body["style_type"], "style_weight":0.8});
        }
        let host = if body["minimax_endpoint"] == "cn" {
            "api.minimaxi.com"
        } else {
            "api.minimax.io"
        };
        let reply = request(
            &app,
            Method::POST,
            &format!("https://{host}/v1/image_generation"),
            headers,
            Some(json_bytes(&payload)),
        )
        .await?;
        let code = reply.status();
        let value = reply.json::<Value>().await.unwrap_or_default();
        if !code.is_success()
            || (storage::truthy(&value["base_resp"]) && value["base_resp"]["status_code"] != 0)
        {
            let message = [&value["base_resp"]["status_msg"], &value["message"]]
                .into_iter()
                .find(|v| storage::truthy(v))
                .cloned()
                .unwrap_or_else(|| json!(format!("HTTP {}", code.as_u16())));
            return Ok((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": message})),
            )
                .into_response());
        }
        let image = &value["data"]["image_base64"][0];
        if !storage::truthy(image) {
            return Ok((
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": "MiniMax did not return image data."})),
            )
                .into_response());
        }
        Ok(Json(json!({"image":image, "format":"jpeg"})).into_response())
    }
    .await;
    result.unwrap_or_else(|error: ImageError| error.response(None))
}

async fn nano_generate(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let result: ImageResult<Value> = async {
        let key = credentials(&app, "api_key_nanogpt").await?;
        let headers = authenticated(
            headers("application/json"),
            HeaderName::from_static("x-api-key"),
            &key,
        )?;
        let body = body.map_or_else(|| json!({}), |Json(value)| value);
        let response = request(
            &app,
            Method::POST,
            &format!("{}/generate-image", crate::model_compat::nanogpt_api(&app)),
            headers,
            Some(json_bytes(&body)),
        )
        .await?;
        let data = response_json(check_status_with_text(response).await?).await?;
        let choice = &data["data"][0];
        let mut image = choice["b64_json"].clone();
        if !storage::truthy(&image) && storage::truthy(&choice["url"]) {
            image = download_image(&app, &choice["url"], true).await?;
        }
        if !storage::truthy(&image) {
            return Err(ImageError::Internal);
        }
        Ok(json!({"image": image}))
    }
    .await;
    result.map_or_else(
        |error| error.response(None),
        |body| Json(body).into_response(),
    )
}

async fn hugging_face_generate(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let result: ImageResult<Value> = async {
        let key = credentials(&app, "api_key_huggingface").await?;
        let headers = authenticated(
            headers("application/json"),
            header::AUTHORIZATION,
            &format!("Bearer {key}"),
        )?;
        let body = body.map_or(Value::Null, |Json(value)| value);
        let model = storage::string_coercion(body.get("model"));
        let payload = body
            .get("prompt")
            .map_or_else(|| json!({}), |prompt| json!({"inputs": prompt}));
        let response = request(
            &app,
            Method::POST,
            &format!("{HUGGING_FACE}/{model}"),
            headers,
            Some(json_bytes(&payload)),
        )
        .await?;
        Ok(json!({"image": encode_image(check_status(response)?).await?}))
    }
    .await;
    result.map_or_else(
        |error| error.response(None),
        |body| Json(body).into_response(),
    )
}

async fn stability_generate(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let result: ImageResult<String> = async {
        let key = credentials(&app, "api_key_stability").await?;
        let body = body.map_or(Value::Null, |Json(value)| value);
        let model = match body["model"].as_str() {
            Some("stable-image-ultra") => "ultra",
            Some("stable-image-core") => "core",
            Some("stable-diffusion-3") => "sd3",
            _ => return Err(ImageError::Internal),
        };
        let (content_type, payload) = stability_form(&body["payload"])?;
        let mut headers = authenticated(
            HeaderMap::new(),
            header::AUTHORIZATION,
            &format!("Bearer {key}"),
        )?;
        headers.insert(header::CONTENT_TYPE, content_type);
        headers.insert(header::ACCEPT, HeaderValue::from_static("image/*"));
        let response = request(
            &app,
            Method::POST,
            &format!("{STABILITY}/{model}"),
            headers,
            Some(payload),
        )
        .await?;
        encode_image(check_status(response)?).await
    }
    .await;
    result.map_or_else(
        |error| error.response(None),
        |text| Html(text).into_response(),
    )
}

fn stability_form(payload: &Value) -> ImageResult<(HeaderValue, Bytes)> {
    let entries = match payload {
        Value::Object(fields) => {
            let mut entries: Vec<_> = fields.iter().collect();
            entries.sort_by_key(|(key, _)| {
                key.parse::<u32>()
                    .ok()
                    .filter(|index| index.to_string() == **key)
                    .unwrap_or(u32::MAX)
            });
            entries
                .into_iter()
                .map(|(key, value)| (key.clone(), storage::string_coercion(Some(value))))
                .collect()
        }
        Value::Array(items) => items
            .iter()
            .enumerate()
            .map(|(index, value)| (index.to_string(), storage::string_coercion(Some(value))))
            .collect(),
        Value::String(text) => text
            .encode_utf16()
            .enumerate()
            .map(|(index, value)| (index.to_string(), String::from_utf16_lossy(&[value])))
            .collect(),
        Value::Null => return Err(ImageError::Internal),
        _ => Vec::new(),
    };
    let boundary = format!("----SillyTavernFormBoundary{}", Uuid::new_v4().simple());
    let content_type = HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}"))
        .map_err(internal)?;
    let mut body = Vec::new();
    for (name, value) in entries {
        let name = form_line_endings(&name)
            .replace('\r', "%0D")
            .replace('\n', "%0A")
            .replace('"', "%22");
        let value = form_line_endings(&value);
        write!(
            body,
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        )
        .expect("writing to a byte buffer cannot fail");
    }
    write!(body, "--{boundary}--").expect("writing to a byte buffer cannot fail");
    Ok((content_type, Bytes::from(body)))
}

fn form_line_endings(value: &str) -> String {
    value
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\r\n")
}

async fn bfl_generate(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let result: ImageResult<Value> = async {
        let key = credentials(&app, "api_key_bfl").await?;
        let body = body.map_or(Value::Null, |Json(value)| value);
        let model = storage::string_coercion(body.get("model"));
        let payload = bfl_payload(&model, &body)?;
        let request_headers = authenticated(
            headers("application/json"),
            HeaderName::from_static("x-key"),
            &key,
        )?;
        let submitted = request(
            &app,
            Method::POST,
            &format!("{BFL}/{model}"),
            request_headers,
            Some(json_bytes(&payload)),
        )
        .await?;
        let task = response_json(check_status(submitted)?).await?;
        if task.is_null() {
            return Err(ImageError::Internal);
        }
        let polling_url = if task["polling_url"].is_null() {
            format!(
                "{BFL}/get_result?id={}",
                storage::string_coercion(task.get("id"))
            )
        } else {
            storage::string_coercion(task.get("polling_url"))
        };
        let request_headers =
            authenticated(HeaderMap::new(), HeaderName::from_static("x-key"), &key)?;
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(2500)).await;
            let response = request(
                &app,
                Method::GET,
                &polling_url,
                request_headers.clone(),
                None,
            )
            .await?;
            let result = response_json(check_status(response)?).await?;
            match result["status"].as_str() {
                Some("Pending") => {}
                Some("Ready") => {
                    let sample = &result["result"]["sample"];
                    let image = download_image(&app, sample, false).await?;
                    return Ok(json!({"image": image}));
                }
                _ => return Err(ImageError::Internal),
            }
        }
        // The baseline leaves the connection open if every poll is pending.
        future::pending().await
    }
    .await;
    result.map_or_else(
        |error| error.response(None),
        |body| Json(body).into_response(),
    )
}

fn bfl_payload(model: &str, body: &Value) -> ImageResult<Value> {
    let mut payload = select_fields(
        body,
        &[
            "prompt",
            "steps",
            "guidance",
            "width",
            "height",
            "prompt_upsampling",
            "seed",
        ],
    );
    payload.entry("seed").or_insert(Value::Null);
    payload.insert("safety_tolerance".into(), json!(6));
    payload.insert("output_format".into(), json!("jpeg"));
    if model.ends_with("-ultra") {
        let width = storage::number_coercion(body.get("width"));
        let height = storage::number_coercion(body.get("height"));
        payload.insert(
            "aspect_ratio".into(),
            json!(bfl_aspect_ratio(width, height)?),
        );
        for key in ["steps", "guidance", "width", "height", "prompt_upsampling"] {
            payload.shift_remove(key);
        }
    } else if model.ends_with("-pro-1.1") {
        payload.shift_remove("steps");
        payload.shift_remove("guidance");
    }
    Ok(Value::Object(payload))
}

fn bfl_aspect_ratio(mut width: f64, mut height: f64) -> ImageResult<String> {
    let (minimum, maximum) = (9.0 / 21.0, 21.0 / 9.0);
    if !width.is_finite() || !height.is_finite() {
        return Err(ImageError::Internal);
    }
    let ratio = width / height;
    if ratio < minimum {
        height = (width / minimum + 0.5).floor();
    } else if ratio > maximum {
        width = (height * maximum + 0.5).floor();
    }
    let (mut divisor, mut remainder) = (width, height);
    while remainder != 0.0 {
        (divisor, remainder) = (remainder, divisor % remainder);
    }
    if divisor == 0.0 {
        return Ok("NaN:NaN".into());
    }
    Ok(format!(
        "{}:{}",
        width / divisor + 0.0,
        height / divisor + 0.0
    ))
}
