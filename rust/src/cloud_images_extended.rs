use std::{
    future,
    path::Path,
    sync::{
        Arc, Mutex,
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
use url::Url;

use crate::{
    AppState,
    accounts::Profile,
    js_locale,
    model_compat::{headers, json_bytes, select_fields, send_json_value, status},
    network::ConnectionInfo,
    secrets, storage,
};

const CHUTES: &str =
    "https://api.chutes.ai/chutes/?template=diffusion&include_public=true&limit=999";
const ELECTRON_HUB: &str = "https://api.electronhub.ai/v1";
const COMFY_FAILED: &str = "ComfyUI returned an error.";
const FAL_FAILED: &str = "FAL.AI failed to generate image.";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/sd/chutes/models", post(chutes_models))
        .route("/api/sd/chutes/generate", post(chutes_generate))
        .route("/api/sd/comfyrunpod/ping", post(runpod_ping))
        .route("/api/sd/comfyrunpod/generate", post(runpod_generate))
        .route("/api/sd/electronhub/models", post(electron_models))
        .route("/api/sd/electronhub/generate", post(electron_generate))
        .route("/api/sd/electronhub/sizes", post(electron_sizes))
        .route("/api/sd/falai/models", post(fal_models))
        .route("/api/sd/falai/generate", post(fal_generate))
}

enum ImageFailure {
    MissingKey,
    Internal,
    Message(String),
    Detail(Value),
}

impl IntoResponse for ImageFailure {
    fn into_response(self) -> Response {
        match self {
            Self::MissingKey => status(StatusCode::BAD_REQUEST),
            Self::Internal => status(StatusCode::INTERNAL_SERVER_ERROR),
            Self::Message(message) => {
                (StatusCode::INTERNAL_SERVER_ERROR, Html(message)).into_response()
            }
            Self::Detail(value) => {
                (StatusCode::INTERNAL_SERVER_ERROR, send_json_value(value)).into_response()
            }
        }
    }
}

type ImageResult<T = Json<Value>> = Result<T, ImageFailure>;

fn internal(_: impl Sized) -> ImageFailure {
    ImageFailure::Internal
}

fn message(text: impl Into<String>) -> ImageFailure {
    ImageFailure::Message(text.into())
}

async fn auth(
    app: &AppState,
    secret: &'static str,
    scheme: &str,
    media: Option<&'static str>,
) -> ImageResult<HeaderMap> {
    let profile = app.clone();
    let key = storage::blocking(move || secrets::active_secret(&profile, secret, None))
        .await
        .map_err(internal)?
        .filter(|key| !key.is_empty())
        .ok_or(ImageFailure::MissingKey)?;
    let mut outgoing = media.map(headers).unwrap_or_default();
    let mut value = HeaderValue::from_str(&format!("{scheme} {key}")).map_err(internal)?;
    value.set_sensitive(true);
    outgoing.insert(header::AUTHORIZATION, value);
    Ok(outgoing)
}

async fn fetch(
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
        Err(ImageFailure::Internal)
    }
}

async fn response_json(response: reqwest::Response) -> ImageResult<Value> {
    let bytes = response.bytes().await.map_err(internal)?;
    let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes));
    serde_json::from_str(&text).map_err(internal)
}

async fn image_bytes(response: reqwest::Response) -> ImageResult {
    let bytes = response.bytes().await.map_err(internal)?;
    Ok(Json(json!({"image": STANDARD.encode(bytes)})))
}

fn body_value(body: Option<Json<Value>>) -> Value {
    body.map_or(Value::Null, |Json(body)| body)
}

fn insert_field(target: &mut Map<String, Value>, field: &str, value: Option<&Value>) {
    if let Some(value) = value {
        target.insert(field.into(), value.clone());
    } else {
        target.shift_remove(field);
    }
}

async fn chutes_models(Profile(app): Profile) -> ImageResult {
    let headers = auth(&app, "api_key_chutes", "Bearer", Some("application/json")).await?;
    let data = response_json(check_status(
        fetch(&app, Method::GET, CHUTES, headers, None).await?,
    )?)
    .await?;
    let items = data["items"].as_array().ok_or(ImageFailure::Internal)?;
    let mut options = Vec::with_capacity(items.len());
    for item in items {
        if item.is_null() {
            return Err(ImageFailure::Internal);
        }
        options.push(item.get("name"));
    }
    if options.len() > 1
        && options
            .iter()
            .flatten()
            .any(|value| !value.is_string() && !value.is_null())
    {
        return Err(ImageFailure::Internal);
    }
    options.sort_by(|a, b| {
        a.and_then(Value::as_str)
            .map_or(std::cmp::Ordering::Equal, |a| {
                js_locale::compare(a, &storage::string_coercion(*b))
            })
    });
    let options = options
        .into_iter()
        .map(|name| name.map_or_else(|| json!({}), |name| json!({"value": name, "text": name})))
        .collect();
    Ok(Json(Value::Array(options)))
}

async fn chutes_generate(Profile(app): Profile, body: Option<Json<Value>>) -> ImageResult {
    let headers = auth(&app, "api_key_chutes", "Bearer", Some("application/json")).await?;
    let body = body_value(body);
    let mut outgoing = select_fields(&body, &["model", "prompt", "negative_prompt"]);
    for (source, destination, default) in [
        ("guidance_scale", "guidance_scale", 7),
        ("width", "width", 1024),
        ("height", "height", 1024),
        ("steps", "num_inference_steps", 10),
    ] {
        let value = body.get(source).filter(|value| storage::truthy(value));
        outgoing.insert(
            destination.into(),
            value.cloned().unwrap_or_else(|| json!(default)),
        );
    }
    let response = fetch(
        &app,
        Method::POST,
        "https://image.chutes.ai/generate",
        headers,
        Some(json_bytes(&Value::Object(outgoing))),
    )
    .await?;
    image_bytes(check_status(response)?).await
}

async fn electron_models(Profile(app): Profile) -> ImageResult {
    let headers = auth(
        &app,
        "api_key_electronhub",
        "Bearer",
        Some("application/json"),
    )
    .await?;
    let response = fetch(
        &app,
        Method::GET,
        &format!("{ELECTRON_HUB}/models"),
        headers,
        None,
    )
    .await?;
    let data = response_json(check_status(response)?).await?;
    let models = data["data"]
        .as_array()
        .ok_or(ImageFailure::Internal)?
        .iter()
        .filter_map(|item| {
            let model = item.as_object()?;
            let endpoints = model.get("endpoints")?.as_array()?;
            if !endpoints
                .iter()
                .any(|endpoint| endpoint.as_str() == Some("/v1/images/generations"))
            {
                return None;
            }
            let mut outgoing = model.clone();
            insert_field(&mut outgoing, "value", model.get("id"));
            insert_field(&mut outgoing, "text", model.get("name"));
            Some(Value::Object(outgoing))
        })
        .collect();
    Ok(Json(Value::Array(models)))
}

async fn electron_generate(Profile(app): Profile, body: Option<Json<Value>>) -> ImageResult {
    let headers = auth(
        &app,
        "api_key_electronhub",
        "Bearer",
        Some("application/json"),
    )
    .await?;
    let body = body_value(body);
    let mut outgoing = select_fields(&body, &["model", "prompt"]);
    outgoing.insert("response_format".into(), json!("b64_json"));
    for field in ["size", "quality"] {
        insert_field(
            &mut outgoing,
            field,
            body.get(field).filter(|value| storage::truthy(value)),
        );
    }
    let response = fetch(
        &app,
        Method::POST,
        &format!("{ELECTRON_HUB}/images/generations"),
        headers,
        Some(json_bytes(&Value::Object(outgoing))),
    )
    .await?;
    let data = response_json(check_status(response)?).await?;
    let image = &data["data"][0]["b64_json"];
    if !storage::truthy(image) {
        return Err(ImageFailure::Internal);
    }
    Ok(Json(json!({"image": image})))
}

async fn electron_sizes(Profile(app): Profile, body: Option<Json<Value>>) -> ImageResult {
    let body = body_value(body);
    let model = storage::string_coercion(body.get("model"));
    let response = fetch(
        &app,
        Method::GET,
        &format!("{ELECTRON_HUB}/models/{model}"),
        headers("application/json"),
        None,
    )
    .await?;
    let data = response_json(check_status(response)?).await?;
    let sizes = &data["sizes"];
    if !storage::truthy(sizes) {
        return Err(ImageFailure::Internal);
    }
    Ok(Json(json!({"sizes": sizes})))
}

fn runpod_url(base: &str, suffix: &str) -> ImageResult<String> {
    let path = format!("{}/{}", base.trim_end_matches('/'), suffix);
    let mut segments = path.split('?');
    let head = segments.next().unwrap_or_default();
    let tail = segments.collect::<Vec<_>>();
    let path = if tail.is_empty() {
        head.to_owned()
    } else {
        format!("{head}?{}", tail.join("&"))
    };
    Url::parse(&path)
        .map(|url| url.to_string())
        .map_err(|_| message("Invalid URL"))
}

fn runpod_base(body: &Value) -> ImageResult<&str> {
    body.get("url").and_then(Value::as_str).ok_or_else(|| {
        message(format!(
            "Url must be a string. Received {}",
            storage::string_coercion(body.get("url"))
        ))
    })
}

async fn runpod_ping(Profile(app): Profile, body: Option<Json<Value>>) -> ImageResult<Response> {
    let auth = auth(&app, "api_key_comfy_runpod", "Bearer", None).await?;
    let body = body_value(body);
    let base = runpod_base(&body).map_err(internal)?;
    let target = runpod_url(base, "health").map_err(internal)?;
    let response = fetch(&app, Method::GET, &target, auth, None).await?;
    let data = response_json(check_status(response)?).await?;
    if data["workers"].is_null() {
        return Err(ImageFailure::Internal);
    }
    Ok(status(StatusCode::OK))
}

struct RunPodJob {
    id: Mutex<String>,
    finished: AtomicBool,
}

async fn runpod_generate(
    Profile(app): Profile,
    ConnectInfo(connection): ConnectInfo<ConnectionInfo>,
    body: Option<Json<Value>>,
) -> ImageResult<Response> {
    let auth = auth(&app, "api_key_comfy_runpod", "Bearer", None).await?;
    let body = body_value(body);
    let base = runpod_base(&body)?;
    let run_url = runpod_url(base, "run")?;
    let job = Arc::new(RunPodJob {
        id: Mutex::new("undefined".into()),
        finished: AtomicBool::new(false),
    });
    let (closed, mut aborted) = tokio::sync::watch::channel(false);
    {
        let client = app.model_http.clone();
        let base = base.to_owned();
        let auth = auth.clone();
        let job = job.clone();
        connection.replace_close_handler(move || {
            closed.send_replace(true);
            if job.finished.load(Ordering::Acquire) {
                return;
            }
            let id = job.id.lock().expect("RunPod job lock poisoned");
            let Ok(cancel) = runpod_url(&base, &format!("cancel/{id}")) else {
                return;
            };
            tokio::spawn(async move {
                let _ = client.fetch(Method::POST, &cancel, auth, None).await;
            });
        });
    }
    let result = tokio::select! {
        result = runpod_job(&app, &auth, &body, base, &run_url, &job) => result,
        _ = aborted.wait_for(|closed| *closed) => return Ok(StatusCode::INTERNAL_SERVER_ERROR.into_response()),
    };
    job.finished.store(true, Ordering::Release);
    result.map(IntoResponse::into_response)
}

async fn runpod_job(
    app: &AppState,
    auth: &HeaderMap,
    body: &Value,
    base: &str,
    run_url: &str,
    job: &RunPodJob,
) -> ImageResult {
    let prompt = body.get("prompt");
    let workflow = match serde_json::from_str::<Value>(&storage::string_coercion(prompt)) {
        Ok(value) if !value.is_null() => value.get("prompt").cloned(),
        Ok(_) => return Err(message("Cannot read properties of null (reading 'prompt')")),
        Err(error) if error.is_eof() => return Err(message("Unexpected end of JSON input")),
        Err(_) if prompt.is_none() => return Err(message("\"undefined\" is not valid JSON")),
        Err(_) => return Err(message("Invalid JSON input")),
    };
    let outgoing = match workflow {
        Some(value) if storage::truthy(&value["input"]["workflow"]) => value,
        Some(value) => json!({"input": {"workflow": value}}),
        None => json!({"input": {}}),
    };
    let mut post_headers = auth.clone();
    post_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain;charset=UTF-8"),
    );
    let response = fetch(
        app,
        Method::POST,
        run_url,
        post_headers,
        Some(json_bytes(&outgoing)),
    )
    .await
    .map_err(|_| message(COMFY_FAILED))?;
    let data = response_json(check_status(response).map_err(|_| message(COMFY_FAILED))?)
        .await
        .map_err(|_| message(COMFY_FAILED))?;
    let id = storage::string_coercion(data.get("id"));
    *job.id.lock().expect("RunPod job lock poisoned") = id.clone();
    let poll_url = runpod_url(base, &format!("status/{id}"))?;
    loop {
        let response = fetch(app, Method::GET, &poll_url, auth.clone(), None)
            .await
            .map_err(|_| message(COMFY_FAILED))?;
        let data = response_json(check_status(response).map_err(|_| message(COMFY_FAILED))?)
            .await
            .map_err(|_| message(COMFY_FAILED))?;
        if storage::truthy(&data["output"]) {
            let images = data["output"]
                .get("images")
                .ok_or_else(|| message("Cannot read properties of undefined (reading '0')"))?;
            if images.is_null() {
                return Err(message("Cannot read properties of null (reading '0')"));
            }
            let item = &images[0];
            if storage::truthy(item) {
                let filename = item["filename"]
                    .as_str()
                    .ok_or_else(|| message("Invalid image filename"))?;
                let format = Path::new(filename)
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .filter(|ext| !ext.is_empty())
                    .map_or_else(|| "png".into(), str::to_lowercase);
                let mut outgoing = Map::new();
                outgoing.insert("format".into(), json!(format));
                insert_field(&mut outgoing, "data", item.get("data"));
                return Ok(Json(Value::Object(outgoing)));
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn fal_models(Profile(app): Profile) -> ImageResult {
    let models_url = "https://fal.ai/api/models?categories=text-to-image";
    let mut page = json!(1);
    let mut models = Vec::new();
    loop {
        let page_query = storage::string_coercion(Some(&page));
        let response = fetch(
            &app,
            Method::GET,
            &format!("{models_url}&page={page_query}"),
            HeaderMap::new(),
            None,
        )
        .await?;
        let data = response_json(check_status(response)?).await?;
        for item in data["items"].as_array().ok_or(ImageFailure::Internal)? {
            let title = item["title"].as_str().ok_or(ImageFailure::Internal)?;
            let lower = title.to_lowercase();
            if !["inpainting", "control", "upscale", "lora"]
                .iter()
                .any(|excluded| lower.contains(excluded))
            {
                models.push((title.to_owned(), item.get("modelUrl").cloned()));
            }
        }
        let current = data.get("page");
        page = match current {
            Some(Value::String(page)) => json!(format!("{page}1")),
            _ => json!(storage::number_coercion(current) + 1.0),
        };
        let more = match (page.as_str(), data["pages"].as_str()) {
            (Some(page), Some(pages)) => page.encode_utf16().cmp(pages.encode_utf16()).is_lt(),
            _ => {
                storage::number_coercion(Some(&page)) < storage::number_coercion(data.get("pages"))
            }
        };
        if !more {
            break;
        }
    }
    models.sort_by(|a, b| js_locale::compare(&a.0, &b.0));
    let options = models
        .into_iter()
        .map(|(title, model_url)| {
            let model_url = model_url
                .as_ref()
                .and_then(Value::as_str)
                .ok_or(ImageFailure::Internal)?;
            let model = model_url.split("fal-ai/").nth(1);
            let mut option = Map::new();
            if let Some(model) = model {
                option.insert("value".into(), json!(model));
            }
            option.insert(
                "text".into(),
                json!(format!("{title} ({})", model.unwrap_or("undefined"))),
            );
            Ok(Value::Object(option))
        })
        .collect::<ImageResult<Vec<_>>>()?;
    Ok(Json(Value::Array(options)))
}

async fn fal_generate(Profile(app): Profile, body: Option<Json<Value>>) -> ImageResult {
    let auth = auth(&app, "api_key_falai", "Key", None).await?;
    let body = body_value(body);
    let model = storage::string_coercion(body.get("model"));
    let mut outgoing = select_fields(&body, &["prompt"]);
    outgoing.insert(
        "image_size".into(),
        Value::Object(select_fields(&body, &["width", "height"])),
    );
    insert_field(&mut outgoing, "num_inference_steps", body.get("steps"));
    outgoing.insert("seed".into(), body["seed"].clone());
    insert_field(&mut outgoing, "guidance_scale", body.get("guidance"));
    outgoing.insert("enable_safety_checker".into(), json!(false));
    outgoing.insert("safety_tolerance".into(), json!(6));
    let mut post_headers = auth.clone();
    post_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let response = fetch(
        &app,
        Method::POST,
        &format!("https://queue.fal.run/fal-ai/{model}"),
        post_headers,
        Some(json_bytes(&Value::Object(outgoing))),
    )
    .await?;
    let task = response_json(check_status(response)?).await?;
    let status_url = storage::string_coercion(task.get("status_url"));
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(2500)).await;
        let response = fetch(&app, Method::GET, &status_url, auth.clone(), None).await?;
        let job = response_json(check_status(response)?).await?;
        match job["status"].as_str() {
            Some("IN_QUEUE" | "IN_PROGRESS") => continue,
            Some("COMPLETED") => {
                let url = storage::string_coercion(job.get("response_url"));
                let data = response_json(fetch(&app, Method::GET, &url, auth.clone(), None).await?)
                    .await?;
                if !data["detail"].is_null() {
                    let item = data["detail"].get(0).ok_or_else(|| {
                        message("Cannot read properties of undefined (reading 'loc')")
                    })?;
                    let location = item.get("loc").ok_or_else(|| {
                        message("Cannot read properties of undefined (reading '1')")
                    })?;
                    let field = storage::string_coercion(location.get(1));
                    let description = storage::string_coercion(item.get("msg"));
                    return Err(message(format!("{field}: {description}")));
                }
                let images = data
                    .get("images")
                    .ok_or_else(|| message("Cannot read properties of undefined (reading '0')"))?;
                let first = images.get(0).ok_or_else(|| {
                    message("Cannot read properties of undefined (reading 'url')")
                })?;
                let image = storage::string_coercion(first.get("url"));
                return image_bytes(fetch(&app, Method::GET, &image, auth, None).await?).await;
            }
            _ if storage::truthy(&job) => return Err(ImageFailure::Detail(job)),
            _ => return Err(message(FAL_FAILED)),
        }
    }
    future::pending().await
}
