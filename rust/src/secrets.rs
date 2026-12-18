use crate::accounts::Profile;

use std::{io, path::Path};

use axum::{
    Json, Router,
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    routing::post,
};
use serde_json::{Map, Value, json};

use crate::{ApiError, ApiResult, App, AppState, catalog, storage};

const SECRET_KEYS: &[&str] = &[
    "api_key_horde",
    "api_key_mancer",
    "api_key_vllm",
    "api_key_aphrodite",
    "api_key_tabby",
    "api_key_openai",
    "api_key_novel",
    "api_key_claude",
    "deepl",
    "libre",
    "libre_url",
    "lingva_url",
    "api_key_openrouter",
    "api_key_ai21",
    "oneringtranslator_url",
    "deeplx_url",
    "api_key_makersuite",
    "api_key_vertexai",
    "api_key_serpapi",
    "api_key_togetherai",
    "api_key_mistralai",
    "api_key_custom",
    "api_key_ooba",
    "api_key_infermaticai",
    "api_key_dreamgen",
    "api_key_nomicai",
    "api_key_koboldcpp",
    "api_key_llamacpp",
    "api_key_cohere",
    "api_key_perplexity",
    "api_key_groq",
    "api_key_azure_tts",
    "api_key_featherless",
    "api_key_huggingface",
    "api_key_stability",
    "api_key_custom_openai_tts",
    "api_key_custom_openai_sd",
    "api_key_tavily",
    "api_key_chutes",
    "api_key_electronhub",
    "api_key_nanogpt",
    "api_key_bfl",
    "api_key_comfy_runpod",
    "api_key_falai",
    "api_key_generic",
    "api_key_deepseek",
    "api_key_serper",
    "api_key_aimlapi",
    "api_key_xai",
    "api_key_fireworks",
    "vertexai_service_account_json",
    "api_key_minimax",
    "minimax_group_id",
    "api_key_moonshot",
    "api_key_cometapi",
    "api_key_azure_openai",
    "api_key_zai",
    "api_key_siliconflow",
    "api_key_elevenlabs",
    "api_key_fish_audio",
    "api_key_pollinations",
    "volcengine_app_id",
    "volcengine_access_key",
    "api_key_workers_ai",
];
const EXPOSED_KEYS: &[&str] = &[
    "libre_url",
    "lingva_url",
    "oneringtranslator_url",
    "deeplx_url",
];

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/secrets/read", post(read))
        .route("/api/secrets/write", post(write))
        .route("/api/secrets/view", post(view))
        .route("/api/secrets/find", post(find))
        .route("/api/secrets/delete", post(delete))
        .route("/api/secrets/rotate", post(rotate))
        .route("/api/secrets/rename", post(rename))
        .route("/api/secrets/settings", post(settings))
}

fn allow_exposure(app: &App) -> bool {
    catalog::config_bool(&app.config, "allowKeysExposure", false)
}

fn load(path: &Path) -> ApiResult<Map<String, Value>> {
    match storage::read_json(path) {
        Ok(value) => Ok(value),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Map::new()),
        Err(_) => Err(ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not read credential file",
        )),
    }
}

fn new_record(value: &str, label: Value, active: bool) -> Value {
    json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "value": value,
        "label": label,
        "active": active,
    })
}

fn credential<'a>(records: &'a Value, id: Option<&Value>) -> Option<&'a Value> {
    records.as_array()?.iter().find(|record| {
        if let Some(id) = id.filter(|value| storage::truthy(value)) {
            record.get("id") == Some(id)
        } else {
            storage::truthy(&record["active"])
        }
    })
}

pub fn active_secret(app: &App, key: &str, id: Option<&str>) -> ApiResult<Option<String>> {
    let all = load(&storage::path(&app.user_data.profile, &["secrets.json"])?)?;
    let Some(records) = all.get(key) else {
        return Ok(None);
    };
    let id = id.map(|id| json!(id));
    Ok(credential(records, id.as_ref())
        .and_then(|entry| entry["value"].as_str())
        .map(str::to_owned))
}

fn masked(value: &str) -> String {
    if value.encode_utf16().count() <= 10 {
        return "**********".to_owned();
    }
    let mut suffix = [0; 3];
    let mut position = suffix.len();
    for ch in value.chars().rev() {
        let mut pair = [0; 2];
        for unit in ch.encode_utf16(&mut pair).iter().rev() {
            position -= 1;
            suffix[position] = *unit;
            if position == 0 {
                return format!("*******{}", String::from_utf16_lossy(&suffix));
            }
        }
    }
    unreachable!("more than ten UTF-16 units");
}

fn public_state(all: &Map<String, Value>, expose: bool) -> ApiResult<Value> {
    let mut state = Map::with_capacity(SECRET_KEYS.len());
    let hosts = all
        .keys()
        .map(String::as_str)
        .filter(|key| key.starts_with("api_key_host_"));
    for key in SECRET_KEYS.iter().copied().chain(hosts) {
        let entries = all
            .get(key)
            .and_then(Value::as_array)
            .filter(|entries| !entries.is_empty());
        let Some(entries) = entries else {
            state.insert(key.to_owned(), Value::Null);
            continue;
        };
        let expose = expose || EXPOSED_KEYS.contains(&key);
        let entries = entries
            .iter()
            .map(|entry| {
                let mut row = Map::new();
                for name in ["id", "label", "active"] {
                    if let Some(value) = entry.get(name) {
                        row.insert(name.to_owned(), value.clone());
                    }
                }
                if expose {
                    if let Some(value) = entry.get("value") {
                        row.insert("value".to_owned(), value.clone());
                    }
                } else {
                    let value = entry["value"].as_str().ok_or(ApiError(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Invalid stored credential",
                    ))?;
                    row.insert("value".to_owned(), json!(masked(value)));
                }
                Ok(Value::Object(row))
            })
            .collect::<ApiResult<Vec<_>>>()?;
        state.insert(key.to_owned(), Value::Array(entries));
    }
    Ok(Value::Object(state))
}

async fn read(Profile(app): Profile) -> Json<Value> {
    let result = storage::blocking(move || {
        let path = storage::path(&app.user_data.profile, &["secrets.json"])?;
        let all = load(&path)?;
        if !path.exists() {
            let _lock = app.user_data.writes.blocking_lock();
            if !path.exists() {
                storage::write_json(&path, &json!({}))?;
            }
        }
        public_state(&all, allow_exposure(&app))
    })
    .await;
    Json(result.unwrap_or_else(|_| json!({})))
}

async fn write(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or(Value::Null, |Json(value)| value);
    let activate = match body.get("activate") {
        None => true,
        Some(Value::Bool(value)) => *value,
        _ => return invalid("Invalid key or value"),
    };
    if !storage::truthy(&body["key"]) || !body["value"].is_string() {
        return invalid("Invalid key or value");
    }
    respond(
        storage::blocking(move || {
            let _lock = app.user_data.writes.blocking_lock();
            let path = storage::path(&app.user_data.profile, &["secrets.json"])?;
            let mut all = load(&path)?;
            let key = storage::string_coercion(body.get("key"));
            let entries = all.entry(key).or_insert(Value::Null);
            if !entries.is_array() {
                *entries = json!([]);
            }
            let entries = entries.as_array_mut().unwrap();
            if activate {
                for entry in entries.iter_mut() {
                    if let Some(entry) = entry.as_object_mut() {
                        entry.insert("active".into(), json!(false));
                    }
                }
            }
            let record = new_record(
                body["value"].as_str().unwrap(),
                body.get("label").cloned().unwrap_or(json!("Unlabeled")),
                activate,
            );
            let id = record["id"].clone();
            entries.push(record);
            storage::write_pretty_json(&path, &Value::Object(all))?;
            Ok(Json(json!({ "id": id })).into_response())
        })
        .await,
    )
}

async fn settings(Profile(app): Profile) -> Json<Value> {
    Json(json!({ "allowKeysExposure": allow_exposure(&app) }))
}

async fn view(Profile(app): Profile) -> Response {
    if !allow_exposure(&app) {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    respond(
        storage::blocking(move || {
            let all = load(&storage::path(&app.user_data.profile, &["secrets.json"])?)?;
            let active = all
                .into_iter()
                .filter_map(|(key, records)| {
                    if key == "_migrated" {
                        return None;
                    }
                    let value = credential(&records, None)?.get("value")?.clone();
                    Some((key, value))
                })
                .collect::<Map<_, _>>();
            Ok(Json(active).into_response())
        })
        .await,
    )
}

async fn find(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or(Value::Null, |Json(value)| value);
    if !storage::truthy(&body["key"]) {
        return invalid("Key is required");
    }
    let key = storage::string_coercion(body.get("key"));
    if !allow_exposure(&app)
        && !body["key"]
            .as_str()
            .is_some_and(|key| EXPOSED_KEYS.contains(&key))
    {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    respond(
        storage::blocking(move || {
            let all = load(&storage::path(&app.user_data.profile, &["secrets.json"])?)?;
            let Some(entries) = all.get(&key).filter(|value| {
                SECRET_KEYS.contains(&key.as_str())
                    && value.as_array().is_some_and(|entries| !entries.is_empty())
            }) else {
                return Ok((StatusCode::NOT_FOUND, "Not Found").into_response());
            };
            let value = credential(entries, body.get("id"))
                .and_then(|entry| entry.get("value"))
                .filter(|value| storage::truthy(value))
                .cloned()
                .unwrap_or(json!(""));
            Ok(Json(json!({ "value": value })).into_response())
        })
        .await,
    )
}

enum Change {
    Delete,
    Rotate,
    Rename,
}

async fn delete(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    change(app, body, Change::Delete).await
}

async fn rotate(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    change(app, body, Change::Rotate).await
}

async fn rename(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    change(app, body, Change::Rename).await
}

async fn change(app: AppState, body: Option<Json<Value>>, operation: Change) -> Response {
    let body = body.map_or(Value::Null, |Json(value)| value);
    if !storage::truthy(&body["key"])
        || (!matches!(operation, Change::Delete) && !storage::truthy(&body["id"]))
        || (matches!(operation, Change::Rename) && !storage::truthy(&body["label"]))
    {
        return invalid(if matches!(operation, Change::Rename) {
            "Key, ID, and label are required"
        } else {
            "Key and ID are required"
        });
    }
    respond(
        storage::blocking(move || {
            let _lock = app.user_data.writes.blocking_lock();
            let key = storage::string_coercion(body.get("key"));
            let path = storage::path(&app.user_data.profile, &["secrets.json"])?;
            let mut all = load(&path)?;
            let Some(entries) = all.get_mut(&key).and_then(Value::as_array_mut) else {
                if matches!(operation, Change::Rename) && !path.exists() {
                    storage::write_json(&path, &json!({}))?;
                }
                return Ok(StatusCode::NO_CONTENT.into_response());
            };
            let position = entries.iter().position(|entry| {
                if storage::truthy(&body["id"]) {
                    entry["id"] == body["id"]
                } else {
                    storage::truthy(&entry["active"])
                }
            });
            match operation {
                Change::Delete => {
                    if let Some(position) = position {
                        entries.remove(position);
                    }
                    if entries.is_empty() {
                        all.shift_remove(&key);
                    } else if !entries
                        .iter()
                        .any(|entry| storage::truthy(&entry["active"]))
                        && let Some(entry) = entries[0].as_object_mut()
                    {
                        entry.insert("active".into(), json!(true));
                    }
                }
                Change::Rotate => {
                    let Some(position) = position else {
                        return Ok(StatusCode::NO_CONTENT.into_response());
                    };
                    for (index, entry) in entries.iter_mut().enumerate() {
                        if let Some(entry) = entry.as_object_mut() {
                            entry.insert("active".into(), json!(index == position));
                        }
                    }
                }
                Change::Rename => {
                    let Some(position) = position else {
                        return Ok(StatusCode::NO_CONTENT.into_response());
                    };
                    if let Some(entry) = entries[position].as_object_mut() {
                        entry.insert("label".into(), body["label"].clone());
                    }
                }
            }
            storage::write_pretty_json(&path, &Value::Object(all))?;
            Ok(StatusCode::NO_CONTENT.into_response())
        })
        .await,
    )
}

fn respond(result: ApiResult<Response>) -> Response {
    result.unwrap_or_else(|_| {
        (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
    })
}

fn invalid(message: &'static str) -> Response {
    (StatusCode::BAD_REQUEST, Html(message)).into_response()
}
