#[path = "settings_catalog.rs"]
mod settings_catalog;
pub(crate) use settings_catalog::stamp as file_stamp;

use crate::accounts::Profile;

use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Json, Router,
    extract::{OriginalUri, Path as UrlPath, Request, State},
    http::{HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, post},
};
use serde_json::{Value, json};
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::{
    ApiError, ApiResult, App, AppState, characters, js_locale, startup_config, storage, worldinfo,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .merge(settings_catalog::routes())
        .route("/api/settings/get", post(settings))
        .route("/api/settings/save", post(save_settings))
        .route("/api/themes/save", post(save_theme))
        .route("/api/themes/delete", post(delete_theme))
        .route("/api/moving-ui/save", post(save_moving_ui))
        .route("/api/quick-replies/list", post(quick_replies))
        .route("/api/quick-replies/save", post(save_quick_reply))
        .route("/api/quick-replies/delete", post(delete_quick_reply))
        .route("/api/presets/save", post(save_preset))
        .route("/api/presets/delete", post(delete_preset))
        .route("/api/presets/restore", post(restore_preset))
        .route("/api/sd/comfy/workflows", post(workflows))
        .route("/api/groups/all", post(groups))
        .route("/api/groups/create", post(create_group))
        .route("/api/groups/edit", post(edit_group))
        .route("/api/groups/delete", post(delete_group))
        .route("/api/avatars/get", post(avatars))
        .route("/characters/{*path}", any(asset))
        .route("/backgrounds/{*path}", any(asset))
        .route("/User%20Avatars/{*path}", any(asset))
        .route("/user/images/{*path}", any(asset))
        .route("/user/files/{*path}", any(asset))
        .route("/assets/{*path}", any(asset))
}

fn json_collection(dir: &Path) -> ApiResult<Vec<(String, String, Value)>> {
    let mut result = Vec::new();
    for file in storage::list(dir, "json")? {
        let path = storage::path(dir, &[&file])?;
        if let Ok(raw) = fs::read_to_string(path)
            && let Ok(value) = serde_json::from_str(&raw)
        {
            result.push((file, raw, value));
        }
    }
    Ok(result)
}

fn config_value<'a>(config: &'a serde_yaml::Value, key: &str) -> Option<&'a serde_yaml::Value> {
    let mut value = config;
    for part in key.split('.') {
        value = value.get(part)?;
    }
    Some(value)
}

pub fn config_bool(config: &serde_yaml::Value, key: &str, default: bool) -> bool {
    let text_bool = |value: &str| !value.is_empty() && !value.trim().eq_ignore_ascii_case("false");
    if let Some(value) = startup_config::environment_value(key) {
        return text_bool(&value);
    }
    config_value(config, key).map_or(default, |value| {
        value.as_str().map_or_else(
            || serde_json::to_value(value).is_ok_and(|value| storage::truthy(&value)),
            text_bool,
        )
    })
}

pub fn config_json(config: &serde_yaml::Value, key: &str, default: Value) -> Value {
    if let Some(value) = startup_config::environment_value(key) {
        if let Ok(value) = serde_json::from_str(&value) {
            return value;
        }
        return json!(value);
    }
    config_value(config, key)
        .and_then(|value| serde_json::to_value(value).ok())
        .unwrap_or(default)
}

pub fn config_text(config: &serde_yaml::Value, key: &str) -> Option<String> {
    startup_config::environment_value(key)
        .or_else(|| config_value(config, key)?.as_str().map(str::to_owned))
}

pub fn config_number(config: &serde_yaml::Value, key: &str, default: f64) -> f64 {
    static NUMBER_PREFIX: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let number = NUMBER_PREFIX.get_or_init(|| {
        regex::Regex::new(
            r"^[+-]?(?:Infinity|(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+)(?:[eE][+-]?[0-9]+)?)",
        )
        .expect("valid decimal number pattern")
    });
    let parse = |value: &str| number.find(value.trim_start())?.as_str().parse().ok();
    if let Some(value) = startup_config::environment_value(key) {
        return parse(&value).unwrap_or(default);
    }
    config_value(config, key)
        .and_then(|value| value.as_f64().or_else(|| parse(value.as_str()?)))
        .unwrap_or(default)
}

pub(crate) fn bytes_value(value: &Value) -> u64 {
    if let Some(number) = value.as_u64() {
        return number;
    }
    let Some(value) = value.as_str() else {
        return 0;
    };
    let normalized = value.trim().to_ascii_lowercase();
    let split = normalized
        .find(|ch: char| !ch.is_ascii_digit() && ch != '.')
        .unwrap_or(normalized.len());
    let (amount, unit) = normalized.split_at(split);
    let amount = amount.parse::<f64>().unwrap_or(0.0);
    let multiplier = match unit.trim() {
        "" | "b" => 1.0,
        "kb" => 1024.0,
        "kib" => 1024.0,
        "mb" => 1_048_576.0,
        "mib" => 1_048_576.0,
        "gb" => 1_073_741_824.0,
        "gib" => 1_073_741_824.0,
        "tb" => 1_099_511_627_776.0,
        "pb" => 1_125_899_906_842_624.0,
        _ => 0.0,
    };
    (amount * multiplier) as u64
}

pub(crate) fn character_bootstrap(app: &App) -> bool {
    config_bool(&app.config, "performance.lazyLoadCharacters", false)
        && config_bool(&app.config, "performance.characterCatalogStartup", false)
}

async fn settings(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let result = storage::blocking(move || {
        let body = body.as_ref().map(|Json(value)| value);
        let extensions = config_bool(&app.config, "extensions.enabled", true);
        let lazy_presets = settings_catalog::lazy_presets(&app)
            && body.is_some_and(|value| value["supportsLazyPresets"] == true);
        let lazy_quick_replies = extensions
            && settings_catalog::lazy_quick_replies(&app)
            && body.is_some_and(|value| value["supportsLazyQuickReplies"] == true);
        let raw = fs::read_to_string(storage::path(&app.user_data.profile, &["settings.json"])?)?;
        let world_names = worldinfo::names(&app)?;
        let mut result = json!({
            "settings": raw,
            "enable_extensions": extensions,
            "enable_extensions_auto_update": config_bool(&app.config, "extensions.autoUpdate", true),
            "enable_accounts": config_bool(&app.config, "enableUserAccounts", false),
            "request_compression": {
                "enabled": config_bool(&app.config, "performance.requestCompression.enabled", false),
                "minPayloadSize": bytes_value(&config_json(&app.config, "performance.requestCompression.minPayloadSize", json!("256kb"))),
                "maxPayloadSize": bytes_value(&config_json(&app.config, "performance.requestCompression.maxPayloadSize", json!("8mb"))),
                "timeout": config_number(&app.config, "performance.requestCompression.timeout", 3000.0),
            },
            "world_names": world_names,
        });
        if character_bootstrap(&app) {
            result["characterCatalogStartup"] = json!(true);
        }
        if lazy_presets {
            result["lazyPresets"] = json!(true);
        }
        if lazy_quick_replies {
            result["lazyQuickReplies"] = json!(true);
        }
        for (dir, values, names) in [
            (
                "NovelAI Settings",
                "novelai_settings",
                "novelai_setting_names",
            ),
            ("OpenAI Settings", "openai_settings", "openai_setting_names"),
            (
                "KoboldAI Settings",
                "koboldai_settings",
                "koboldai_setting_names",
            ),
            (
                "TextGen Settings",
                "textgenerationwebui_presets",
                "textgenerationwebui_preset_names",
            ),
        ] {
            if lazy_presets {
                break;
            }
            let mut records = json_collection(&storage::path(&app.user_data.profile, &[dir])?)?;
            records.sort_by(|left, right| js_locale::compare(&left.0, &right.0));
            let (labels, contents): (Vec<_>, Vec<_>) = records
                .into_iter()
                .map(|(file, raw, _)| (file.strip_suffix(".json").unwrap_or(&file).to_owned(), raw))
                .unzip();
            result[names] = json!(labels);
            result[values] = json!(contents);
        }
        for (dir, key, skip) in [
            ("themes", "themes", false),
            ("movingUI", "movingUIPresets", false),
            ("QuickReplies", "quickReplyPresets", lazy_quick_replies),
            ("instruct", "instruct", lazy_presets),
            ("context", "context", lazy_presets),
            ("sysprompt", "sysprompt", lazy_presets),
            ("reasoning", "reasoning", lazy_presets),
        ] {
            if skip {
                continue;
            }
            let values: Vec<_> = json_collection(&storage::path(&app.user_data.profile, &[dir])?)?
                .into_iter()
                .map(|(_, _, value)| value)
                .collect();
            result[key] = json!(values);
        }
        Ok(Json(result))
    })
    .await;
    match result {
        Ok(response) => response.into_response(),
        Err(_) => settings_catalog::express_status(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn save_settings(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    if !body.is_object() {
        return Err(ApiError::bad("Settings must be a JSON object"));
    }
    let runtime = tokio::runtime::Handle::current();
    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let path = storage::path(&app.user_data.profile, &["settings.json"])?;
        storage::write_pretty_json(&path, &body)?;
        if let Err(error) = crate::settings_snapshots::schedule_autosave(&app, &runtime) {
            eprintln!("Could not back up settings: {}", error.1);
        }
        Ok(Json(json!({ "result": "ok" })))
    })
    .await
}

async fn save_theme(Profile(app): Profile, body: Option<Json<Value>>) -> ApiResult<Response> {
    let Some(Json(body)) = body.filter(|Json(body)| storage::truthy(&body["name"])) else {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    };
    storage::blocking(move || {
        let name = storage::string_coercion(body.get("name"));
        let filename = storage::sanitize_filename(&format!("{name}.json"));
        let _lock = app.user_data.writes.blocking_lock();
        let path = storage::path(&app.user_data.profile, &["themes", &filename])?;
        storage::write_pretty_json(&path, &body)?;
        Ok(StatusCode::OK.into_response())
    })
    .await
}

async fn delete_theme(Profile(app): Profile, body: Option<Json<Value>>) -> ApiResult<StatusCode> {
    let Some(Json(body)) = body.filter(|Json(body)| storage::truthy(&body["name"])) else {
        return Ok(StatusCode::BAD_REQUEST);
    };
    storage::blocking(move || {
        let name = storage::string_coercion(body.get("name"));
        let filename = storage::sanitize_filename(&format!("{name}.json"));
        let _lock = app.user_data.writes.blocking_lock();
        let path = storage::path(&app.user_data.profile, &["themes", &filename])?;
        match fs::remove_file(path) {
            Ok(()) => Ok(StatusCode::OK),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(StatusCode::NOT_FOUND),
            Err(error) => Err(ApiError::internal(error)),
        }
    })
    .await
}

async fn save_moving_ui(Profile(app): Profile, body: Option<Json<Value>>) -> ApiResult<StatusCode> {
    let Some(Json(body)) = body.filter(|Json(body)| storage::truthy(&body["name"])) else {
        return Ok(StatusCode::BAD_REQUEST);
    };
    storage::blocking(move || {
        let name = storage::string_coercion(body.get("name"));
        let filename = storage::sanitize_filename(&format!("{name}.json"));
        let _lock = app.user_data.writes.blocking_lock();
        let path = storage::path(&app.user_data.profile, &["movingUI", &filename])?;
        storage::write_pretty_json(&path, &body)?;
        Ok(StatusCode::OK)
    })
    .await
}

async fn groups(Profile(app): Profile) -> ApiResult<Json<Value>> {
    storage::blocking(move || {
        let dir = storage::path(&app.user_data.profile, &["groups"])?;
        let chat_dir = storage::path(&app.user_data.profile, &["group chats"])?;
        let mut groups = Vec::new();
        for name in storage::list(&dir, "json")? {
            let path = storage::path(&dir, &[&name])?;
            let Ok(mut group) = storage::read_json::<Value>(&path) else {
                continue;
            };
            if !group.is_object() {
                continue;
            }
            let created = fs::metadata(path)?.created().unwrap_or(UNIX_EPOCH);
            let chats: BTreeSet<_> = group["chats"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|id| format!("{id}.jsonl"))
                .collect();
            let (size, last) = characters::chat_stats(&chat_dir, chats.iter().map(String::as_str))?;
            group["chat_size"] = json!(size);
            group["date_last_chat"] = json!(last);
            group["date_added"] = json!(storage::millis(created));
            group["create_date"] = json!(storage::iso_date(created));
            groups.push(group);
        }
        Ok(Json(json!(groups)))
    })
    .await
}

fn images(app: &App, folder: &str) -> ApiResult<Vec<String>> {
    let dir = storage::path(&app.user_data.profile, &[folder])?;
    let mut names = Vec::new();
    for ext in ["avif", "bmp", "gif", "jpeg", "jpg", "png", "webp"] {
        names.extend(storage::list(&dir, ext)?);
    }
    names.sort();
    Ok(names)
}

async fn avatars(Profile(app): Profile) -> ApiResult<Json<Vec<String>>> {
    storage::blocking(move || images(&app, "User Avatars").map(Json)).await
}

async fn serve(request: Request, file: std::path::PathBuf) -> ApiResult<Response> {
    if !tokio::fs::try_exists(&file).await.unwrap_or(false) {
        return Ok((StatusCode::NOT_FOUND, "Not Found").into_response());
    }
    let response = ServeFile::new(file)
        .oneshot(request)
        .await
        .map_err(ApiError::internal)?;
    Ok(response.into_response())
}

async fn asset(
    Profile(app): Profile,
    OriginalUri(uri): OriginalUri,
    UrlPath(path): UrlPath<String>,
    mut request: Request,
) -> ApiResult<Response> {
    let route = uri.path();
    let prefix = [
        ("/User%20Avatars/", "User Avatars"),
        ("/user/images/", "user/images"),
        ("/user/files/", "user/files"),
        ("/characters/", "characters"),
        ("/backgrounds/", "backgrounds"),
        ("/assets/", "assets"),
    ]
    .into_iter()
    .find(|(prefix, _)| route.starts_with(prefix))
    .ok_or_else(ApiError::missing)?;
    let parts: Vec<_> = path.split('/').collect();
    if parts.iter().any(|part| part.starts_with('.')) {
        return Err(ApiError::missing());
    }
    let base = storage::path(
        &app.user_data.profile,
        &prefix.1.split('/').collect::<Vec<_>>(),
    )?;
    // Express sendFile serves the body for every method except HEAD. The
    // request has already passed the login and CSRF checks with its own method.
    if request.method() != Method::HEAD {
        *request.method_mut() = Method::GET;
    }
    let file = storage::path(&base, &parts)?;
    let mime = mime_guess::from_path(&file).first_raw().unwrap_or_default();
    let firefox = request
        .headers()
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|agent| agent.contains("Firefox/"));
    let mut response = serve(request, file).await?;
    if response.status().is_success() || response.status() == StatusCode::NOT_MODIFIED {
        if mime == "text/xml" && response.status().is_success() {
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/xml"),
            );
        }
        if matches!(
            mime,
            "text/html"
                | "application/xhtml+xml"
                | "image/svg+xml"
                | "text/xml"
                | "application/xml"
        ) {
            response.headers_mut().insert(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(
                    "sandbox allow-scripts allow-forms allow-popups allow-modals allow-downloads",
                ),
            );
        }
        if firefox && mime.starts_with("image/") {
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("must-understand, no-store"),
            );
        }
    }
    Ok(response)
}

fn quick_reply_path(app: &App, payload: &Value) -> ApiResult<std::path::PathBuf> {
    let name = storage::string_coercion(payload.get("name"));
    let filename = storage::sanitize_filename(&format!("{name}.json"));
    storage::path(&app.user_data.profile, &["QuickReplies", &filename])
}

async fn quick_replies(Profile(app): Profile) -> ApiResult<Json<Vec<Value>>> {
    storage::blocking(move || {
        let dir = storage::path(&app.user_data.profile, &["QuickReplies"])?;
        Ok(Json(
            json_collection(&dir)?
                .into_iter()
                .map(|(_, _, value)| value)
                .collect(),
        ))
    })
    .await
}

async fn save_quick_reply(Profile(app): Profile, body: Option<Json<Value>>) -> ApiResult<Response> {
    let Some(Json(body)) = body.filter(|Json(body)| storage::truthy(&body["name"])) else {
        return Ok(settings_catalog::express_status(StatusCode::BAD_REQUEST));
    };
    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        storage::write_pretty_json(&quick_reply_path(&app, &body)?, &body)?;
        Ok(settings_catalog::express_status(StatusCode::OK))
    })
    .await
}

async fn delete_quick_reply(
    Profile(app): Profile,
    body: Option<Json<Value>>,
) -> ApiResult<Response> {
    let Some(Json(body)) = body.filter(|Json(body)| storage::truthy(&body["name"])) else {
        return Ok(settings_catalog::express_status(StatusCode::BAD_REQUEST));
    };
    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        match fs::remove_file(quick_reply_path(&app, &body)?) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(settings_catalog::express_status(StatusCode::OK))
    })
    .await
}

struct PresetKind {
    dir: &'static str,
    content_type: &'static str,
}

fn preset_kind(body: &Value) -> ApiResult<PresetKind> {
    let (dir, content_type) = match storage::string(body, "apiId")? {
        "kobold" | "koboldhorde" => ("KoboldAI Settings", "kobold_preset"),
        "novel" => ("NovelAI Settings", "novel_preset"),
        "textgenerationwebui" => ("TextGen Settings", "textgen_preset"),
        "openai" => ("OpenAI Settings", "openai_preset"),
        "instruct" => ("instruct", "instruct"),
        "context" => ("context", "context"),
        "sysprompt" => ("sysprompt", "sysprompt"),
        "reasoning" => ("reasoning", "reasoning"),
        _ => return Err(ApiError::bad("Unknown preset type")),
    };
    Ok(PresetKind { dir, content_type })
}

async fn save_preset(Profile(app): Profile, body: Option<Json<Value>>) -> ApiResult<Response> {
    let Some(Json(body)) = body else {
        return Ok(settings_catalog::express_status(StatusCode::BAD_REQUEST));
    };
    let name = body["name"]
        .as_str()
        .map(storage::sanitize_filename)
        .unwrap_or_default();
    let (Ok(kind), Some(preset)) = (
        preset_kind(&body),
        body.get("preset").filter(|preset| storage::truthy(preset)),
    ) else {
        return Ok(settings_catalog::express_status(StatusCode::BAD_REQUEST));
    };
    if name.is_empty() {
        return Ok(settings_catalog::express_status(StatusCode::BAD_REQUEST));
    }
    let preset = preset.clone();
    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let file = storage::path(&app.user_data.profile, &[kind.dir, &format!("{name}.json")])?;
        storage::write_pretty_json(&file, &preset)?;
        Ok(Json(json!({ "name": name })).into_response())
    })
    .await
}

async fn delete_preset(Profile(app): Profile, body: Option<Json<Value>>) -> ApiResult<Response> {
    let Some(Json(body)) = body else {
        return Ok(settings_catalog::express_status(StatusCode::BAD_REQUEST));
    };
    let name = body["name"]
        .as_str()
        .map(storage::sanitize_filename)
        .unwrap_or_default();
    let Ok(kind) = preset_kind(&body) else {
        return Ok(settings_catalog::express_status(StatusCode::BAD_REQUEST));
    };
    if name.is_empty() {
        return Ok(settings_catalog::express_status(StatusCode::BAD_REQUEST));
    }
    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let status = match fs::remove_file(storage::path(
            &app.user_data.profile,
            &[kind.dir, &format!("{name}.json")],
        )?) {
            Ok(()) => StatusCode::OK,
            Err(error) if error.kind() == io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
            Err(error) => return Err(error.into()),
        };
        Ok(settings_catalog::express_status(status))
    })
    .await
}

async fn restore_preset(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    storage::blocking(move || {
        let kind = preset_kind(&body)?;
        let name = storage::string(&body, "name")?;
        let content = app.root.join("default/content");
        let index: Vec<Value> = storage::read_json(&content.join("index.json"))?;
        let default_path = index
            .iter()
            .filter(|entry| entry["type"] == kind.content_type)
            .filter_map(|entry| entry["filename"].as_str())
            .find(|filename| {
                Path::new(filename)
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    == Some(name)
            });
        let result = if let Some(filename) = default_path {
            let preset: Value = storage::read_json(&content.join(filename))?;
            json!({ "isDefault": true, "preset": preset })
        } else {
            json!({ "isDefault": false, "preset": {} })
        };
        Ok(Json(result))
    })
    .await
}

async fn workflows(Profile(app): Profile) -> ApiResult<Json<Vec<String>>> {
    storage::blocking(move || {
        Ok(Json(storage::list(
            &storage::path(&app.user_data.profile, &["user", "workflows"])?,
            "json",
        )?))
    })
    .await
}

pub async fn user_css(State(app): State<AppState>, request: Request) -> ApiResult<Response> {
    let path = storage::path(&app.data_root, &["_css", "user.css"])?;
    if path.is_file() {
        return serve(request, path).await;
    }
    Ok(([(axum::http::header::CONTENT_TYPE, "text/css")], "").into_response())
}

pub(crate) fn read_image_index(app: &App) -> ApiResult<Value> {
    let path = storage::path(&app.user_data.profile, &["image-metadata.json"])?;
    Ok(storage::read_json(&path)
        .unwrap_or_else(|_| json!({ "version": 1, "images": {}, "folders": [] })))
}

pub(crate) fn write_image_index(app: &App, index: &Value) -> ApiResult<()> {
    let path = storage::path(&app.user_data.profile, &["image-metadata.json"])?;
    storage::write_pretty_json(&path, index).map_err(Into::into)
}

async fn create_group(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Json<Value>> {
    if !body.is_object() {
        return Err(ApiError::bad("Group must be an object"));
    }
    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let mut timestamp = storage::millis(SystemTime::now());
        let (id, path) = loop {
            let id = timestamp.to_string();
            let path = storage::path(&app.user_data.profile, &["groups", &format!("{id}.json")])?;
            if !path.try_exists()? {
                break (id, path);
            }
            timestamp += 1;
        };
        let mut group = json!({
            "id": id, "name": "New Group", "members": [], "disabled_members": [],
            "allow_self_responses": false, "activation_strategy": 0, "generation_mode": 0,
            "chat_id": id, "chats": [id], "auto_mode_delay": 5,
            "generation_mode_join_prefix": "", "generation_mode_join_suffix": "",
        });
        for field in [
            "name",
            "members",
            "disabled_members",
            "activation_strategy",
            "generation_mode",
            "chat_id",
            "chats",
            "auto_mode_delay",
            "generation_mode_join_prefix",
            "generation_mode_join_suffix",
        ] {
            if let Some(value) = body.get(field).filter(|value| !value.is_null()) {
                group[field] = value.clone();
            }
        }
        for field in ["avatar_url", "fav"] {
            if let Some(value) = body.get(field) {
                group[field] = value.clone();
            }
        }
        group["allow_self_responses"] = json!(storage::truthy(&body["allow_self_responses"]));
        storage::write_json(&path, &group)?;
        Ok(Json(group))
    })
    .await
}

fn group_path(app: &App, id: &Value) -> ApiResult<PathBuf> {
    if !storage::truthy(id) {
        return Err(ApiError::bad("Missing group ID"));
    }
    let id = storage::string_coercion(Some(id));
    if id.contains(['/', '\0']) || (cfg!(windows) && id.contains('\\')) {
        return Err(ApiError::bad("Invalid group ID"));
    }
    let filename = storage::sanitize_filename(&format!("{id}.json"));
    storage::path(&app.user_data.profile, &["groups", &filename])
}

async fn edit_group(Profile(app): Profile, Json(mut body): Json<Value>) -> ApiResult<Response> {
    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let path = match group_path(&app, &body["id"]) {
            Ok(path) => path,
            Err(error) if error.0 == StatusCode::BAD_REQUEST => {
                return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
            }
            Err(error) => return Err(error),
        };
        if let Some(group) = body.as_object_mut() {
            group.remove("chat_metadata");
            group.remove("past_metadata");
        }
        storage::write_json(&path, &body)?;
        Ok(Json(json!({ "ok": true })).into_response())
    })
    .await
}

async fn delete_group(Profile(app): Profile, Json(body): Json<Value>) -> ApiResult<Response> {
    storage::blocking(move || {
        let _lock = app.user_data.writes.blocking_lock();
        let path = match group_path(&app, &body["id"]) {
            Ok(path) => path,
            Err(error) if error.0 == StatusCode::BAD_REQUEST => {
                return Ok((StatusCode::BAD_REQUEST, "Bad Request").into_response());
            }
            Err(error) => return Err(error),
        };
        if let Ok(group) = storage::read_json::<Value>(&path)
            && let Some(chats) = group["chats"].as_array()
        {
            let chat_dir = storage::path(&app.user_data.profile, &["group chats"])?;
            for chat in chats {
                let id = storage::string_coercion(Some(chat));
                let filename = storage::sanitize_filename(&format!("{id}.jsonl"));
                let Ok(file) = storage::path(&chat_dir, &[&filename]) else {
                    continue;
                };
                match fs::remove_file(&file) {
                    Ok(()) => app.user_data.previews.blocking_lock().invalidate(&file),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        eprintln!("Could not delete group chats. Clean them up manually: {error}");
                        break;
                    }
                }
            }
        }
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(Json(json!({ "ok": true })).into_response())
    })
    .await
}
