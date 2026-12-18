use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Method, Url};
use serde_json::{Value, json};

use crate::{
    AppState,
    accounts::Profile,
    model_compat::{AbortOnDrop, headers, json_bytes, send_json_value, status},
    model_http::FetchError,
    storage,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/sd/ping", post(webui_ping))
        .route("/api/sd/upscalers", post(webui_upscalers))
        .route("/api/sd/vaes", post(webui_vaes))
        .route("/api/sd/samplers", post(webui_samplers))
        .route("/api/sd/schedulers", post(webui_schedulers))
        .route("/api/sd/models", post(webui_models))
        .route("/api/sd/get-model", post(webui_get_model))
        .route("/api/sd/set-model", post(webui_set_model))
        .route("/api/sd/generate", post(webui_generate))
        .route("/api/sd/sd-next/upscalers", post(sd_next_upscalers))
        .route("/api/sd/sdcpp/ping", post(sdcpp_ping))
        .route("/api/sd/sdcpp/models", post(sdcpp_models))
        .route("/api/sd/sdcpp/generate", post(sdcpp_generate))
        .route("/api/sd/drawthings/ping", post(drawthings_ping))
        .route("/api/sd/drawthings/get-model", post(drawthings_model))
        .route("/api/sd/drawthings/get-upscaler", post(drawthings_upscaler))
        .route("/api/sd/drawthings/generate", post(drawthings_generate))
        .route("/api/sd/comfy/ping", post(comfy_ping))
        .route("/api/sd/comfy/samplers", post(comfy_samplers))
        .route("/api/sd/comfy/models", post(comfy_models))
        .route("/api/sd/comfy/schedulers", post(comfy_schedulers))
        .route("/api/sd/comfy/vaes", post(comfy_vaes))
        .route("/api/sd/comfy/workflow", post(comfy_workflow))
        .route("/api/sd/comfy/save-workflow", post(comfy_save_workflow))
        .route("/api/sd/comfy/delete-workflow", post(comfy_delete_workflow))
        .route("/api/sd/comfy/rename-workflow", post(comfy_rename_workflow))
        .route("/api/sd/comfy/generate", post(comfy_generate))
}

fn request_url(body: &Value, path: &str, join: bool) -> Result<String, FetchError> {
    let base = body["url"]
        .as_str()
        .ok_or_else(|| FetchError::unknown("Invalid URL"))?;
    let mut url = Url::parse(base).map_err(|_| FetchError::unknown("Invalid URL"))?;
    if join {
        let base = format!("{}/", url.as_str().trim_end_matches('/'));
        let base = Url::parse(&base).map_err(|_| FetchError::unknown("Invalid URL"))?;
        Ok(base
            .join(path.trim_start_matches('/'))
            .map_err(|_| FetchError::unknown("Invalid URL"))?
            .to_string())
    } else {
        url.set_path(path);
        Ok(url.to_string())
    }
}

fn auth_headers(body: &Value) -> Result<HeaderMap, FetchError> {
    let auth = storage::string_coercion(body.get("auth"));
    let mut result = headers("");
    let value = format!("Basic {}", STANDARD.encode(auth));
    result.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&value)
            .map_err(|_| FetchError::unknown("Invalid authorization value"))?,
    );
    Ok(result)
}

async fn fetch(
    app: &AppState,
    method: Method,
    url: &str,
    headers: HeaderMap,
    body: Option<Bytes>,
) -> Result<reqwest::Response, FetchError> {
    app.model_http.fetch(method, url, headers, body).await
}

async fn upstream_json(
    app: &AppState,
    method: Method,
    url: &str,
    headers: HeaderMap,
    body: Option<Bytes>,
) -> Result<Value, FetchError> {
    let response = fetch(app, method, url, headers, body).await?;
    if !response.status().is_success() {
        return Err(FetchError::unknown("SD server returned an error."));
    }
    response
        .json()
        .await
        .map_err(|error| FetchError::unknown(error.to_string()))
}

async fn webui_ping(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let result: Result<(), FetchError> = async {
        let url = request_url(&body, "/sdapi/v1/options", false)?;
        let response = fetch(&app, Method::GET, &url, auth_headers(&body)?, None).await?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(FetchError::unknown("SD WebUI returned an error."))
        }
    }
    .await;
    match result {
        Ok(()) => status(StatusCode::OK),
        Err(error) => {
            eprintln!("SD WebUI ping failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn webui_list(
    app: &AppState,
    body: &Value,
    endpoint: &str,
    property: &str,
) -> Result<Value, FetchError> {
    let url = request_url(body, endpoint, false)?;
    let data = upstream_json(app, Method::GET, &url, auth_headers(body)?, None).await?;
    let values = data
        .as_array()
        .ok_or_else(|| FetchError::unknown("SD WebUI returned invalid data."))?;
    Ok(json!(
        values
            .iter()
            .filter_map(|value| value[property].as_str())
            .collect::<Vec<_>>()
    ))
}

async fn webui_upscalers(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let result: Result<Value, FetchError> = async {
        let upscalers = webui_list(&app, &body, "/sdapi/v1/upscalers", "name").await?;
        let latent = webui_list(&app, &body, "/sdapi/v1/latent-upscale-modes", "name").await?;
        let mut names = upscalers
            .as_array()
            .cloned()
            .ok_or_else(|| FetchError::unknown("Invalid upscalers"))?;
        names.splice(1..1, latent.as_array().cloned().unwrap_or_default());
        Ok(json!(names))
    }
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => {
            eprintln!("SD WebUI upscalers failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn webui_vaes(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let result: Result<Value, FetchError> = async {
        let auth = auth_headers(&body)?;
        let auto = request_url(&body, "/sdapi/v1/sd-vae", false)?;
        let forge = request_url(&body, "/sdapi/v1/sd-modules", false)?;
        let (auto_result, forge_result) = tokio::join!(
            upstream_json(&app, Method::GET, &auto, auth.clone(), None),
            upstream_json(&app, Method::GET, &forge, auth, None),
        );
        let data = auto_result.or(forge_result)?;
        let values = data
            .as_array()
            .ok_or_else(|| FetchError::unknown("SD WebUI returned an error."))?;
        Ok(json!(
            values
                .iter()
                .filter_map(|value| value["model_name"].as_str())
                .collect::<Vec<_>>()
        ))
    }
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => {
            eprintln!("SD WebUI VAE list failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn webui_samplers(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    webui_named_list(app, body, "/sdapi/v1/samplers", "name").await
}

async fn webui_schedulers(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    webui_named_list(app, body, "/sdapi/v1/schedulers", "name").await
}

async fn webui_named_list(
    app: AppState,
    body: Option<Json<Value>>,
    endpoint: &str,
    property: &str,
) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    match webui_list(&app, &body, endpoint, property).await {
        Ok(value) => Json(value).into_response(),
        Err(error) => {
            eprintln!("SD WebUI list failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn webui_models(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let result: Result<Value, FetchError> = async {
        let url = request_url(&body, "/sdapi/v1/sd-models", false)?;
        let data = upstream_json(&app, Method::GET, &url, auth_headers(&body)?, None).await?;
        let values = data
            .as_array()
            .ok_or_else(|| FetchError::unknown("SD WebUI returned invalid models."))?;
        Ok(json!(
            values
                .iter()
                .filter_map(|value| value["title"].as_str())
                .map(|title| json!({"value": title, "text": title}))
                .collect::<Vec<_>>()
        ))
    }
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => {
            eprintln!("SD WebUI model list failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn webui_get_model(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let result: Result<Value, FetchError> = async {
        let url = request_url(&body, "/sdapi/v1/options", false)?;
        let data = upstream_json(&app, Method::GET, &url, auth_headers(&body)?, None).await?;
        Ok(data["sd_model_checkpoint"].clone())
    }
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => {
            eprintln!("SD WebUI model read failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn webui_set_model(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let result: Result<(), FetchError> = async {
        let url = request_url(&body, "/sdapi/v1/options", false)?;
        let payload = json!({"sd_model_checkpoint": body["model"]});
        let response = fetch(
            &app,
            Method::POST,
            &url,
            json_headers(&body)?,
            Some(json_bytes(&payload)),
        )
        .await?;
        if !response.status().is_success() {
            return Err(FetchError::unknown("SD WebUI returned an error."));
        }
        let progress_url = request_url(&body, "/sdapi/v1/progress", false)?;
        for _ in 0..10 {
            let progress =
                upstream_json(&app, Method::GET, &progress_url, auth_headers(&body)?, None).await?;
            if progress["progress"].as_f64() == Some(0.0)
                && progress["state"]["job_count"].as_i64() == Some(0)
            {
                break;
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        Ok(())
    }
    .await;
    match result {
        Ok(()) => status(StatusCode::OK),
        Err(error) => {
            eprintln!("SD WebUI model change failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

fn json_headers(body: &Value) -> Result<HeaderMap, FetchError> {
    let mut headers = auth_headers(body)?;
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    Ok(headers)
}

async fn webui_generate(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(mut body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    if let Ok(options_url) = request_url(&body, "/sdapi/v1/options", false)
        && let Ok(options) = upstream_json(
            &app,
            Method::GET,
            &options_url,
            auth_headers(&body).unwrap_or_default(),
            None,
        )
        .await
        && !options
            .as_object()
            .is_some_and(|value| value.contains_key("forge_preset"))
        && let Some(override_settings) = body["override_settings"].as_object_mut()
    {
        override_settings.remove("forge_additional_modules");
    }
    let (url, headers) = match (
        request_url(&body, "/sdapi/v1/txt2img", false),
        json_headers(&body),
    ) {
        (Ok(url), Ok(headers)) => (url, headers),
        (Err(error), _) | (_, Err(error)) => {
            eprintln!("SD WebUI generation request is invalid: {error}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let interrupt = request_url(&body, "/sdapi/v1/interrupt", false);
    let mut abort = interrupt.ok().map(|url| {
        AbortOnDrop::new(
            &app.model_http,
            url,
            auth_headers(&body).unwrap_or_default(),
        )
    });
    let response = fetch(&app, Method::POST, &url, headers, Some(json_bytes(&body))).await;
    let result = match response {
        Ok(response) if response.status().is_success() => response.json::<Value>().await,
        Ok(response) => {
            let message = response.text().await.unwrap_or_default();
            eprintln!("SD WebUI returned an error: {message}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
        Err(error) => {
            eprintln!("SD WebUI generation failed: {error}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    if let Some(abort) = &mut abort {
        abort.finish();
    }
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => {
            eprintln!("SD WebUI returned invalid JSON: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn sd_next_upscalers(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let result: Result<Value, FetchError> = async {
        let url = request_url(&body, "/sdapi/v1/upscalers", false)?;
        let data = upstream_json(&app, Method::GET, &url, auth_headers(&body)?, None).await?;
        let values = data
            .as_array()
            .ok_or_else(|| FetchError::unknown("SD WebUI returned invalid upscalers."))?;
        let mut names = values
            .iter()
            .filter_map(|value| value["name"].as_str())
            .map(|value| json!(value))
            .collect::<Vec<_>>();
        let latent = [
            "Latent",
            "Latent (antialiased)",
            "Latent (bicubic)",
            "Latent (bicubic antialiased)",
            "Latent (nearest)",
            "Latent (nearest-exact)",
        ]
        .into_iter()
        .map(|name| json!(name));
        names.splice(1..1, latent);
        Ok(json!(names))
    }
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => {
            eprintln!("SD.Next upscaler list failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

fn sdcpp_url(body: &Value, path: &str) -> Result<String, FetchError> {
    let base = body["url"]
        .as_str()
        .ok_or_else(|| FetchError::unknown("Invalid URL"))?;
    // url-join appends the path to the original string, even after a query or
    // fragment, and removes slashes immediately before their delimiters.
    let joined = format!("{}{path}", base.trim_end_matches('/'));
    let delimiters = std::sync::LazyLock::force(&URL_JOIN_DELIMITERS);
    let mut joined = delimiters.replace_all(&joined, "$1").into_owned();
    if let Some(query) = joined.find('?') {
        let rest = joined[query + 1..].replace('?', "&");
        joined.truncate(query + 1);
        joined.push_str(&rest);
    }
    Url::parse(&joined)
        .map(|url| url.to_string())
        .map_err(|error| FetchError::unknown(error.to_string()))
}

static URL_JOIN_DELIMITERS: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"/(\?|&|#[^!])").expect("valid URL delimiters"));

fn local_image_response(result: Result<Value, FetchError>) -> Response {
    match result {
        Ok(Value::Number(number)) => {
            // Express 4 interprets res.send(number) as a status code.
            match number.as_u64().and_then(|code| u16::try_from(code).ok()) {
                Some(code @ 200..=999) => {
                    status(StatusCode::from_u16(code).expect("HTTP status code"))
                }
                _ => status(StatusCode::INTERNAL_SERVER_ERROR),
            }
        }
        Ok(value) => send_json_value(value),
        Err(error) => {
            eprintln!("Local image provider failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn sdcpp_ping(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Json(body) = body.unwrap_or(Json(Value::Null));
    let result = async {
        let url = sdcpp_url(&body, "/v1/images/generations")?;
        fetch(&app, Method::OPTIONS, &url, HeaderMap::new(), None).await
    }
    .await;
    local_image_ping(result)
}

async fn sdcpp_models(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Json(body) = body.unwrap_or(Json(Value::Null));
    let result = async {
        let url = sdcpp_url(&body, "/v1/models")?;
        upstream_json(&app, Method::GET, &url, HeaderMap::new(), None).await
    }
    .await;
    local_image_response(result)
}

async fn sdcpp_generate(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Json(body) = body.unwrap_or(Json(Value::Null));
    let result = async {
        let url = sdcpp_url(&body, "/sdapi/v1/txt2img")?;
        let fields = [
            "model",
            "prompt",
            "negative_prompt",
            "width",
            "height",
            "steps",
            "cfg_scale",
            "seed",
            "batch_size",
            "sampler_name",
            "scheduler",
            "clip_skip",
        ];
        let payload = Value::Object(
            fields
                .into_iter()
                .filter_map(|field| {
                    let value = body.get(field)?;
                    if value.is_null()
                        || value.as_str() == Some("")
                        || field == "clip_skip"
                            && storage::number_coercion(Some(value)).partial_cmp(&1.0)
                                != Some(std::cmp::Ordering::Greater)
                    {
                        return None;
                    }
                    Some((field.to_owned(), value.clone()))
                })
                .collect(),
        );
        upstream_json(
            &app,
            Method::POST,
            &url,
            headers("application/json"),
            Some(json_bytes(&payload)),
        )
        .await
    }
    .await;
    local_image_response(result)
}

fn local_image_ping(result: Result<reqwest::Response, FetchError>) -> Response {
    if result.is_ok_and(|reply| reply.status().is_success()) {
        status(StatusCode::OK)
    } else {
        status(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

async fn drawthings_ping(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Json(body) = body.unwrap_or(Json(Value::Null));
    let result = async {
        let url = request_url(&body, "/", false)?;
        fetch(&app, Method::HEAD, &url, HeaderMap::new(), None).await
    }
    .await;
    local_image_ping(result)
}

async fn drawthings_model(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    drawthings_field(&app, body, "model").await
}

async fn drawthings_upscaler(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    drawthings_field(&app, body, "upscaler").await
}

async fn drawthings_field(app: &AppState, body: Option<Json<Value>>, key: &str) -> Response {
    let Json(body) = body.unwrap_or(Json(Value::Null));
    let result = async {
        let url = request_url(&body, "/", false)?;
        let data: Value = fetch(app, Method::GET, &url, HeaderMap::new(), None)
            .await?
            .json()
            .await
            .map_err(|error| FetchError::unknown(error.to_string()))?;
        if data.is_null() {
            return Err(FetchError::unknown("Draw Things returned null"));
        }
        Ok(data.get(key).cloned().unwrap_or(Value::Null))
    }
    .await;
    local_image_response(result)
}

async fn drawthings_generate(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Json(mut body) = body.unwrap_or(Json(Value::Null));
    let result = async {
        let url = request_url(&body, "/sdapi/v1/txt2img", false)?;
        let request_headers = json_headers(&body)?;
        if let Some(payload) = body.as_object_mut() {
            payload.shift_remove("url");
            payload.shift_remove("auth");
        }
        upstream_json(
            &app,
            Method::POST,
            &url,
            request_headers,
            Some(json_bytes(&body)),
        )
        .await
    }
    .await;
    local_image_response(result)
}

async fn comfy_json(app: &AppState, body: &Value, endpoint: &str) -> Result<Value, FetchError> {
    let url = request_url(body, endpoint, true)?;
    upstream_json(app, Method::GET, &url, HeaderMap::new(), None).await
}

async fn comfy_ping(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let result = async {
        let url = request_url(&body, "/system_stats", true)?;
        let response = fetch(&app, Method::GET, &url, HeaderMap::new(), None).await?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(FetchError::unknown("ComfyUI returned an error."))
        }
    }
    .await;
    match result {
        Ok(()) => status(StatusCode::OK),
        Err(error) => {
            eprintln!("ComfyUI ping failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn comfy_samplers(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    comfy_picker(Profile(app), body, "KSampler", "sampler_name").await
}

async fn comfy_schedulers(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    comfy_picker(Profile(app), body, "KSampler", "scheduler").await
}

async fn comfy_vaes(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    comfy_picker(Profile(app), body, "VAELoader", "vae_name").await
}

async fn comfy_picker(
    Profile(app): Profile,
    body: Option<Json<Value>>,
    node: &str,
    input: &str,
) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    match comfy_json(&app, &body, "/object_info").await {
        Ok(data) => Json(data[node]["input"]["required"][input][0].clone()).into_response(),
        Err(error) => {
            eprintln!("ComfyUI metadata request failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn comfy_models(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    match comfy_json(&app, &body, "/object_info").await {
        Ok(data) => {
            let mut models = Vec::new();
            for (node, prefix) in [
                ("CheckpointLoaderSimple", ""),
                ("UNETLoader", "UNet: "),
                ("UnetLoaderGGUF", "GGUF: "),
            ] {
                if let Some(entries) = data[node]["input"]["required"]["ckpt_name"][0]
                    .as_array()
                    .or_else(|| data[node]["input"]["required"]["unet_name"][0].as_array())
                {
                    for entry in entries.iter().filter_map(Value::as_str) {
                        let text = format!("{prefix}{entry}");
                        models.push(json!({
                            "value": entry,
                            "text": text.rsplit_once('.').map_or(text.as_str(), |(stem, _)| stem).replace('_', " ")
                        }));
                    }
                }
            }
            Json(models).into_response()
        }
        Err(error) => {
            eprintln!("ComfyUI models request failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

fn comfy_workflow_directory(app: &crate::App) -> crate::ApiResult<PathBuf> {
    storage::path(&app.user_data.profile, &["user", "workflows"])
}

fn comfy_filename(body: &Value, field: &str) -> String {
    storage::sanitize_filename(&storage::string_coercion(body.get(field)))
}

async fn comfy_workflow(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let result = storage::blocking(move || {
        let directory = comfy_workflow_directory(&app)?;
        let filename = comfy_filename(&body, "file_name");
        let selected = storage::path(&directory, &[&filename])?;
        let selected = if selected.is_file() {
            selected
        } else {
            storage::path(&directory, &["Default_Comfy_Workflow.json"])?
        };
        let data = fs::read_to_string(selected)?;
        Ok(Json(json!(data)))
    })
    .await;
    match result {
        Ok(value) => value.into_response(),
        Err(error) => {
            eprintln!("ComfyUI workflow load failed: {}", error.1);
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn comfy_save_workflow(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let result = storage::blocking(move || {
        let directory = comfy_workflow_directory(&app)?;
        let filename = comfy_filename(&body, "file_name");
        let path = storage::path(&directory, &[&filename])?;
        let data = storage::string_coercion(body.get("workflow"));
        storage::atomic_write(&path, |writer| {
            std::io::Write::write_all(writer, data.as_bytes())
        })?;
        Ok(Json(json!(storage::list(&directory, "json")?)))
    })
    .await;
    match result {
        Ok(value) => value.into_response(),
        Err(error) => {
            eprintln!("ComfyUI workflow save failed: {}", error.1);
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn comfy_delete_workflow(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let result = storage::blocking(move || {
        let directory = comfy_workflow_directory(&app)?;
        let filename = comfy_filename(&body, "file_name");
        let path = storage::path(&directory, &[&filename])?;
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    })
    .await;
    match result {
        Ok(()) => status(StatusCode::OK),
        Err(error) => {
            eprintln!("ComfyUI workflow delete failed: {}", error.1);
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn comfy_rename_workflow(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let old_name = comfy_filename(&body, "old_name");
    let new_name = comfy_filename(&body, "new_name");
    if Path::new(&old_name)
        .extension()
        .is_none_or(|extension| !extension.eq_ignore_ascii_case("json"))
        || Path::new(&new_name)
            .extension()
            .is_none_or(|extension| !extension.eq_ignore_ascii_case("json"))
    {
        return (
            StatusCode::BAD_REQUEST,
            "Only JSON workflow files are allowed",
        )
            .into_response();
    }
    let result = storage::blocking(move || {
        let directory = comfy_workflow_directory(&app)?;
        let old_path = storage::path(&directory, &[&old_name])?;
        let new_path = storage::path(&directory, &[&new_name])?;
        if !old_path.is_file() {
            return Ok(Err((StatusCode::NOT_FOUND, "Workflow not found")));
        }
        if new_path.exists() {
            return Ok(Err((
                StatusCode::CONFLICT,
                "A workflow with that name already exists",
            )));
        }
        fs::rename(old_path, new_path)?;
        Ok(Ok(()))
    })
    .await;
    match result {
        Ok(Ok(())) => status(StatusCode::NO_CONTENT),
        Ok(Err((code, message))) => (code, message).into_response(),
        Err(error) => {
            eprintln!("ComfyUI workflow rename failed: {}", error.1);
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn comfy_generate(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let result = async {
        let prompt_url = request_url(&body, "/prompt", true)?;
        let history_url_base = request_url(&body, "/history/", true)?;
        let interrupt_url = request_url(&body, "/interrupt", true)?;
        let mut abort = AbortOnDrop::new(&app.model_http, interrupt_url, HeaderMap::new());
        let item = async {
            let prompt = body
                .get("prompt")
                .map(|value| storage::string_coercion(Some(value)))
                .unwrap_or_default();
            let response = fetch(
                &app,
                Method::POST,
                &prompt_url,
                HeaderMap::new(),
                Some(Bytes::from(prompt)),
            )
            .await?;
            if !response.status().is_success() {
                return Err(FetchError::unknown("ComfyUI returned an error."));
            }
            let data: Value = response
                .json()
                .await
                .map_err(|error| FetchError::unknown(error.to_string()))?;
            let id = data["prompt_id"]
                .as_str()
                .ok_or_else(|| FetchError::unknown("ComfyUI did not return a prompt ID."))?;
            let history_url = format!("{history_url_base}{id}");
            loop {
                let result = fetch(&app, Method::GET, &history_url, HeaderMap::new(), None).await?;
                if !result.status().is_success() {
                    return Err(FetchError::unknown("ComfyUI returned an error."));
                }
                let history: Value = result
                    .json()
                    .await
                    .map_err(|error| FetchError::unknown(error.to_string()))?;
                if let Some(item) = history.get(id) {
                    return Ok(item.clone());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        .await;
        abort.finish();
        let item = item?;
        if item["status"]["status_str"] == "error" {
            return Err(FetchError::unknown("ComfyUI generation did not succeed."));
        }
        let outputs = item["outputs"]
            .as_object()
            .ok_or_else(|| FetchError::unknown("ComfyUI did not return outputs."))?;
        let image = outputs
            .values()
            .find_map(|output| {
                output["images"]
                    .as_array()
                    .and_then(|items| items.first())
                    .or_else(|| output["gifs"].as_array().and_then(|items| items.first()))
            })
            .ok_or_else(|| FetchError::unknown("ComfyUI did not return recognizable outputs."))?;
        let filename = image["filename"]
            .as_str()
            .ok_or_else(|| FetchError::unknown("ComfyUI returned an invalid image."))?;
        let subfolder = storage::string_coercion(image.get("subfolder"));
        let kind = storage::string_coercion(image.get("type"));
        let view_url = request_url(&body, "/view", true)?;
        let mut view = Url::parse(&view_url).map_err(|_| FetchError::unknown("Invalid URL"))?;
        view.query_pairs_mut()
            .append_pair("filename", filename)
            .append_pair("subfolder", &subfolder)
            .append_pair("type", &kind);
        let response = fetch(&app, Method::GET, view.as_str(), HeaderMap::new(), None).await?;
        if !response.status().is_success() {
            return Err(FetchError::unknown("ComfyUI returned an error."));
        }
        let format = Path::new(filename)
            .extension()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .unwrap_or("png")
            .to_ascii_lowercase();
        let data = response
            .bytes()
            .await
            .map_err(|error| FetchError::unknown(error.to_string()))?;
        Ok(json!({"format": format, "data": STANDARD.encode(data)}))
    }
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => {
            eprintln!("ComfyUI generation failed: {error}");
            (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response()
        }
    }
}
