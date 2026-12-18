use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::ConnectInfo,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Map, Value, json, value::RawValue};

use crate::{
    App, AppState,
    accounts::Profile,
    model_compat::{json_bytes, parse_failure, send_json_value, status},
    model_http::{FetchError, ModelHttp},
    network::ConnectionInfo,
    secrets, storage,
};

const BASE_URL: &str = "https://aihorde.net/api/v2";
const MODEL_METADATA_URL: &str =
    "https://raw.githubusercontent.com/db0/AI-Horde-text-model-reference/main/db.json";
const ANONYMOUS_KEY: &str = "0000000000";
const CACHE_TTL: Duration = Duration::from_secs(60);
const MAX_ATTEMPTS: usize = 200;
const CHECK_INTERVAL: Duration = Duration::from_secs(3);

static CACHE: OnceLock<Mutex<HashMap<&'static str, (Instant, Value)>>> = OnceLock::new();

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/horde/status", post(heartbeat))
        .route("/api/horde/text-models", post(text_models))
        .route("/api/horde/text-workers", post(text_workers))
        .route("/api/horde/cancel-task", post(cancel_text_task))
        .route("/api/horde/task-status", post(text_task_status))
        .route("/api/horde/generate-text", post(generate_text))
        .route("/api/horde/sd-samplers", post(sd_samplers))
        .route("/api/horde/sd-models", post(sd_models))
        .route("/api/horde/generate-image", post(generate_image))
        .route("/api/horde/caption-image", post(caption_image))
        .route("/api/horde/user-info", post(user_info))
}

fn client_agent(app: &App) -> String {
    app.version["agent"]
        .as_str()
        .unwrap_or("SillyTavern:UNKNOWN:Cohee#1207")
        .to_owned()
}

async fn api_key(app: crate::AppState, anonymous: bool) -> Result<String, crate::ApiError> {
    let secret =
        storage::blocking(move || secrets::active_secret(&app, "api_key_horde", None)).await?;
    Ok(secret
        .filter(|key| !key.is_empty())
        .unwrap_or_else(|| if anonymous { ANONYMOUS_KEY } else { "" }.to_owned()))
}

fn request_headers(agent: &str, key: Option<&str>) -> Result<HeaderMap, FetchError> {
    let mut headers = HeaderMap::new();
    headers.insert(
        "client-agent",
        HeaderValue::from_str(agent)
            .map_err(|_| FetchError::unknown("Invalid Horde client agent"))?,
    );
    if let Some(key) = key {
        headers.insert(
            "apikey",
            HeaderValue::from_str(key).map_err(|_| FetchError::unknown("Invalid Horde API key"))?,
        );
    }
    Ok(headers)
}

async fn fetch(
    app: &App,
    method: Method,
    path: &str,
    key: Option<&str>,
    body: Option<Bytes>,
) -> Result<reqwest::Response, FetchError> {
    let mut headers = request_headers(&client_agent(app), key)?;
    if body.is_some() {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
    }
    app.model_http
        .fetch(method, &format!("{BASE_URL}{path}"), headers, body)
        .await
}

async fn sdk_json(
    app: &App,
    method: Method,
    path: &str,
    key: Option<&str>,
    body: Option<Bytes>,
) -> Result<Value, FetchError> {
    let mut headers = request_headers(&client_agent(app), key)?;
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let response = app
        .model_http
        .fetch(method, &format!("{BASE_URL}{path}"), headers, body)
        .await?;
    if !response.status().is_success() {
        return Err(FetchError::unknown(format!(
            "Horde returned {}",
            response.status()
        )));
    }
    response.json().await.map_err(parse_failure)
}

fn cached(name: &'static str, force: bool) -> Option<Value> {
    if force {
        return None;
    }
    let cache = CACHE.get_or_init(Default::default).lock().ok()?;
    let (created, value) = cache.get(name)?;
    (created.elapsed() < CACHE_TTL).then(|| value.clone())
}

fn cache_value(name: &'static str, value: Value) {
    if let Ok(mut cache) = CACHE.get_or_init(Default::default).lock() {
        cache.insert(name, (Instant::now(), value));
    }
}

fn force(body: &Value) -> bool {
    storage::truthy(&body["force"])
}

async fn heartbeat(Profile(app): Profile) -> Response {
    match fetch(&app, Method::GET, "/status/heartbeat", None, None).await {
        Ok(response) => Json(json!({"ok": response.status().is_success()})).into_response(),
        Err(error) => {
            eprintln!("Horde heartbeat failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn text_models(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let refresh = body.as_ref().is_some_and(|Json(body)| force(body));
    if let Some(value) = cached("text-models", refresh) {
        return Json(value).into_response();
    }
    let result = async {
        let response = fetch(&app, Method::GET, "/status/models?type=text", None, None).await?;
        response
            .json::<Value>()
            .await
            .map_err(crate::model_compat::parse_failure)
    }
    .await;
    let mut models = match result {
        Ok(models) => models,
        Err(error) => {
            eprintln!("Could not load Horde text models: {error}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    if let Some(entries) = models.as_array_mut() {
        let metadata = async {
            let response = app
                .model_http
                .fetch(Method::GET, MODEL_METADATA_URL, HeaderMap::new(), None)
                .await?;
            response
                .json::<Value>()
                .await
                .map_err(crate::model_compat::parse_failure)
        }
        .await;
        match metadata {
            Ok(metadata) => {
                for model in entries.iter_mut().filter_map(Value::as_object_mut) {
                    let reference = model
                        .get("name")
                        .and_then(Value::as_str)
                        .and_then(|name| metadata.get(name));
                    let whitelisted = reference.is_some_and(storage::truthy);
                    if let Some(fields) = reference.and_then(Value::as_object) {
                        model.extend(fields.clone());
                    }
                    model.insert("is_whitelisted".into(), json!(whitelisted));
                }
            }
            Err(error) => eprintln!("Could not load Horde text model metadata: {error}"),
        }
    }
    cache_value("text-models", models.clone());
    Json(models).into_response()
}

async fn text_workers(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map(|Json(body)| body).unwrap_or(Value::Null);
    if let Some(value) = cached("text-workers", force(&body)) {
        return Json(value).into_response();
    }
    match fetch(&app, Method::GET, "/workers?type=text", None, None).await {
        Ok(response) => match response.json::<Value>().await {
            Ok(value) => {
                cache_value("text-workers", value.clone());
                Json(value).into_response()
            }
            Err(error) => {
                eprintln!("Could not read Horde workers: {error}");
                status(StatusCode::INTERNAL_SERVER_ERROR)
            }
        },
        Err(error) => {
            eprintln!("Could not load Horde workers: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn cancel_text_task(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let task_id = body
        .as_ref()
        .and_then(|Json(body)| body.get("taskId"))
        .map(|value| storage::string_coercion(Some(value)))
        .unwrap_or_else(|| "undefined".to_owned());
    task_request(&app, &task_id, true).await
}

async fn text_task_status(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let task_id = body
        .as_ref()
        .and_then(|Json(body)| body.get("taskId"))
        .map(|value| storage::string_coercion(Some(value)))
        .unwrap_or_else(|| "undefined".to_owned());
    task_request(&app, &task_id, false).await
}

async fn task_request(app: &App, task_id: &str, cancel: bool) -> Response {
    let path = format!("/generate/text/status/{task_id}");
    let method = if cancel { Method::DELETE } else { Method::GET };
    match fetch(app, method, &path, None, None).await {
        Ok(response) => match response.json::<Value>().await {
            Ok(value) => Json(value).into_response(),
            Err(error) => {
                eprintln!("Could not read Horde task response: {error}");
                status(StatusCode::INTERNAL_SERVER_ERROR)
            }
        },
        Err(error) => {
            eprintln!("Horde task request failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn generate_text(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map(|Json(body)| body).unwrap_or_else(|| json!({}));
    let key = match api_key(app.clone(), true).await {
        Ok(key) => key,
        Err(error) => {
            eprintln!("Could not read Horde API key: {}", error.1);
            return Json(json!({"error": true})).into_response();
        }
    };
    match fetch(
        &app,
        Method::POST,
        "/generate/text/async",
        Some(&key),
        Some(crate::model_compat::json_bytes(&body)),
    )
    .await
    {
        Ok(response) if !response.status().is_success() => {
            let message = response.text().await.unwrap_or_default();
            eprintln!("Horde returned an error: {message}");
            Json(json!({ "error": { "message": message } })).into_response()
        }
        Ok(response) => match response.json::<Value>().await {
            Ok(value) => Json(value).into_response(),
            Err(error) => {
                eprintln!("Could not read Horde generation response: {error}");
                Json(json!({"error": true})).into_response()
            }
        },
        Err(error) => {
            eprintln!("Horde text generation failed: {error}");
            Json(json!({"error": true})).into_response()
        }
    }
}

// The order follows Object.values(ModelGenerationInputStableSamplers) in the locked Horde SDK.
async fn sd_samplers() -> Json<[&'static str; 15]> {
    Json([
        "lcm",
        "k_lms",
        "k_heun",
        "k_euler_a",
        "k_euler",
        "k_dpm_2",
        "k_dpm_2_a",
        "DDIM",
        "PLMS",
        "k_dpm_fast",
        "k_dpm_adaptive",
        "k_dpmpp_2s_a",
        "k_dpmpp_2m",
        "dpmsolver",
        "k_dpmpp_sde",
    ])
}

async fn sd_models(Profile(app): Profile) -> Response {
    match sdk_json(&app, Method::GET, "/status/models", None, None).await {
        Ok(value) => send_json_value(value),
        Err(error) => {
            eprintln!("Could not load Horde image models: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

fn sanitize_image_prompt(prompt: &str) -> String {
    static RULES: OnceLock<Vec<(regex::Regex, &'static str)>> = OnceLock::new();
    let rules = RULES.get_or_init(|| {
        [
            (r"\bgirl\b", "woman"),
            (r"\bboy\b", "man"),
            (r"\bgirls\b", "women"),
            (r"\bboys\b", "men"),
            (r"\b(?:under.age|under.aged|underage|underaged|loli|pedo|pedophile|\w+.year.old|\w+.years.old|minor|prepubescent|minors|shota)\b", ""),
            (r"\b(?:youngster|infant|baby|toddler|child|teen|kid|kiddie|kiddo|teenager|student|preteen|pre.teen)\b", "person"),
            (r"\b(?:young|younger|youthful|youth|small|smaller|smallest|girly|boyish|lil|tiny|teenaged|lit[tl]le|school.aged|school|highschool|kindergarten|teens|children|kids)\b", ""),
        ]
        .into_iter()
        .map(|(pattern, replacement)| {
            // JavaScript's non-Unicode regular expressions have ASCII word boundaries.
            let pattern = pattern.replace('.', r"[^\r\n\u{2028}\u{2029}]");
            let pattern = pattern
                .replace(r"\b", r"(?-u:\b)")
                .replace(r"\w", r"(?-u:\w)");
            (regex::Regex::new(&format!("(?i){pattern}")).expect("valid Horde prompt rule"), replacement)
        })
        .collect()
    });
    let mut sanitized = prompt.to_owned();
    for (pattern, replacement) in rules {
        if let std::borrow::Cow::Owned(replaced) = pattern.replace_all(&sanitized, *replacement) {
            sanitized = replaced;
        }
    }
    sanitized
}

fn image_payload(body: &Value) -> Result<Bytes, FetchError> {
    let prompt = body.get("prompt");
    let mut text = storage::string_coercion(prompt);
    let negative = storage::string_coercion(body.get("negative_prompt"));
    let max_length = 4995_usize.saturating_sub(negative.encode_utf16().count());
    let mut remaining = max_length;
    let mut split_surrogate = None;
    let cut = text.char_indices().find_map(|(index, ch)| {
        if ch.len_utf16() > remaining {
            if remaining == 1 {
                split_surrogate = Some(ch.encode_utf16(&mut [0; 2])[0]);
            }
            Some(index)
        } else {
            remaining -= ch.len_utf16();
            None
        }
    });
    if let Some(cut) = cut {
        text.truncate(cut);
    }
    if storage::truthy(&body["sanitize"]) {
        if cut.is_none() && !body["prompt"].is_string() {
            return Err(FetchError::unknown(
                "Horde prompt sanitization requires a string",
            ));
        }
        text = sanitize_image_prompt(&text);
    }
    let mut params = Map::new();
    for (target, source) in [
        ("sampler_name", "sampler"),
        ("hires_fix", "enable_hr"),
        ("use_gfpgan", "restore_faces"),
        ("cfg_scale", "scale"),
        ("steps", "steps"),
        ("width", "width"),
        ("height", "height"),
    ] {
        if let Some(value) = body.get(source) {
            params.insert(target.into(), value.clone());
        }
    }
    params.insert("karras".into(), json!(storage::truthy(&body["karras"])));
    if let Some(value) = body.get("clip_skip") {
        params.insert("clip_skip".into(), value.clone());
    }
    if storage::number_coercion(body.get("seed")) >= 0.0 {
        params.insert(
            "seed".into(),
            json!(storage::string_coercion(body.get("seed"))),
        );
    }
    params.insert("n".into(), json!(1));
    let mut rest = json!({"params": params, "r2": false});
    if let Some(value) = body.get("nfsw") {
        rest["nsfw"] = value.clone();
    }
    rest["models"] = json!([body["model"]]);

    let mut prompt_json = json!(text).to_string();
    prompt_json.pop();
    // JS substring can cut an emoji between its UTF-16 halves.
    if let Some(surrogate) = split_surrogate {
        use std::fmt::Write;
        write!(&mut prompt_json, "\\u{surrogate:04x}").expect("writing to a string cannot fail");
    }
    let suffix_json = json!(format!(" ### {negative}")).to_string();
    prompt_json.push_str(&suffix_json[1..]);
    let prompt = RawValue::from_string(prompt_json)
        .map_err(|error| FetchError::unknown(error.to_string()))?;
    Ok(Bytes::from(format!(
        "{{\"prompt\":{prompt},{}",
        &rest.to_string()[1..]
    )))
}

async fn cancel_image_request(client: ModelHttp, agent: String, status_path: String) {
    let uri = format!("{BASE_URL}{status_path}");
    let Ok(mut headers) = request_headers(&agent, None) else {
        return;
    };
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if let Err(error) = client.fetch(Method::DELETE, &uri, headers, None).await {
        eprintln!("Could not cancel Horde image generation: {error}");
    }
}

async fn generate_image(
    Profile(app): Profile,
    ConnectInfo(connection): ConnectInfo<ConnectionInfo>,
    body: Option<Json<Value>>,
) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    if !storage::truthy(&body["prompt"]) {
        return status(StatusCode::BAD_REQUEST);
    }
    match generate_image_request(app, &connection, &body).await {
        Ok(response) => response,
        Err(error) => {
            eprintln!("Horde image generation failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn generate_image_request(
    app: AppState,
    connection: &ConnectionInfo,
    body: &Value,
) -> Result<Response, FetchError> {
    let payload = image_payload(body)?;
    let key = api_key(app.clone(), true)
        .await
        .map_err(|error| FetchError::unknown(error.1))?;
    let generation = sdk_json(
        &app,
        Method::POST,
        "/generate/async",
        Some(&key),
        Some(payload),
    )
    .await?;
    if !storage::truthy(&generation["id"]) {
        return Ok(status(StatusCode::BAD_REQUEST));
    }
    let id = storage::string_coercion(generation.get("id"));
    let status_path = format!("/generate/status/{id}");
    let client = app.model_http.clone();
    let agent = client_agent(&app);
    let cancel_path = status_path.clone();
    connection.replace_close_handler(move || {
        tokio::spawn(cancel_image_request(client, agent, cancel_path));
    });
    poll_image(&app, &id, &status_path).await
}

async fn poll_image(app: &App, id: &str, status_path: &str) -> Result<Response, FetchError> {
    let check_path = format!("/generate/check/{id}");
    for _ in 0..MAX_ATTEMPTS {
        tokio::time::sleep(CHECK_INTERVAL).await;
        let check = sdk_json(app, Method::GET, &check_path, None, None).await?;
        // The baseline fetches final results if both flags are present.
        if storage::truthy(&check["done"]) {
            let result = sdk_json(app, Method::GET, status_path, None, None).await?;
            let generation = result["generations"]
                .get(0)
                .filter(|value| !value.is_null())
                .ok_or_else(|| FetchError::unknown("Horde response lacked a generation"))?;
            return Ok(send_json_value(generation["img"].clone()));
        }
        if storage::truthy(&check["faulted"]) {
            return Ok(status(StatusCode::INTERNAL_SERVER_ERROR));
        }
    }
    Ok(status(StatusCode::GATEWAY_TIMEOUT))
}

async fn caption_image(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let Some(Json(body)) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let key = match api_key(app.clone(), true).await {
        Ok(key) => key,
        Err(error) => {
            eprintln!("Could not read Horde API key: {}", error.1);
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let mut request_body = serde_json::Map::new();
    if let Some(image) = body.get("image") {
        request_body.insert("source_image".to_owned(), image.clone());
    }
    request_body.insert("forms".to_owned(), json!([{ "name": "caption" }]));
    let generation = match sdk_json(
        &app,
        Method::POST,
        "/interrogate/async",
        Some(&key),
        Some(json_bytes(&Value::Object(request_body))),
    )
    .await
    {
        Ok(generation) => generation,
        Err(error) => {
            eprintln!("Horde caption submission failed: {error}");
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let Some(id) = generation["id"].as_str() else {
        eprintln!(
            "Horde caption request was rejected: {}",
            generation["message"]
        );
        return status(StatusCode::BAD_REQUEST);
    };
    for _ in 0..MAX_ATTEMPTS {
        tokio::time::sleep(CHECK_INTERVAL).await;
        let result = match sdk_json(
            &app,
            Method::GET,
            &format!("/interrogate/status/{id}"),
            None,
            None,
        )
        .await
        {
            Ok(value) => value,
            Err(error) => {
                eprintln!("Horde caption status request failed: {error}");
                return status(StatusCode::INTERNAL_SERVER_ERROR);
            }
        };
        match result["state"].as_str() {
            Some("done") => {
                if !result.get("forms").is_some_and(|value| !value.is_null()) {
                    return status(StatusCode::INTERNAL_SERVER_ERROR);
                }
                let caption = result["forms"][0]["result"]["caption"]
                    .as_str()
                    .filter(|caption| !caption.is_empty());
                return match caption {
                    Some(caption) => Json(json!({"caption": caption})).into_response(),
                    None => status(StatusCode::INTERNAL_SERVER_ERROR),
                };
            }
            Some("faulted" | "cancelled") => return status(StatusCode::SERVICE_UNAVAILABLE),
            _ => {}
        }
    }
    status(StatusCode::GATEWAY_TIMEOUT)
}

async fn user_info(Profile(app): Profile) -> Response {
    let key = match api_key(app.clone(), false).await {
        Ok(key) => key,
        Err(error) => {
            eprintln!("Could not read Horde API key: {}", error.1);
            return status(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    if key.is_empty() {
        return Json(json!({"anonymous": true})).into_response();
    }
    let shared_key = sdk_json(&app, Method::GET, &format!("/sharedkeys/{key}"), None, None)
        .await
        .ok();
    match sdk_json(&app, Method::GET, "/find_user", Some(&key), None).await {
        Ok(user) => {
            Json(json!({"user": user, "sharedKey": shared_key, "anonymous": false})).into_response()
        }
        Err(error) => {
            eprintln!("Horde user lookup failed: {error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}
