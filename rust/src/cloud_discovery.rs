use std::fmt::Write as _;

use axum::{
    Json, Router,
    body::Bytes,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::post,
};
use serde::Serialize;
use serde_json::{Map, Value, json, value::RawValue};

use crate::{
    AppState,
    accounts::Profile,
    model_compat::{encode_uri_component, headers, json_bytes, status},
    secrets, storage,
};

const ELECTRONHUB_KEY: &str = "api_key_electronhub";
const CHUTES_KEY: &str = "api_key_chutes";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/openai/electronhub/generate-voice",
            post(electronhub_voice),
        )
        .route("/api/openai/electronhub/models", post(electronhub_models))
        .route("/api/openai/chutes/generate-voice", post(chutes_voice))
        .route(
            "/api/openai/chutes/models/embedding",
            post(chutes_embeddings),
        )
        .route(
            "/api/openai/siliconflow/models/embedding",
            post(siliconflow_embeddings),
        )
        .route(
            "/api/openai/workers-ai/models/embedding",
            post(workers_embeddings),
        )
}

enum ProviderError {
    BadRequest,
    Internal,
    UpstreamText(String),
}

type ProviderResult<T> = Result<T, ProviderError>;

impl ProviderError {
    fn response(self, internal_text: bool) -> Response {
        match self {
            Self::BadRequest => status(StatusCode::BAD_REQUEST),
            Self::Internal if internal_text => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("Internal server error"),
            )
                .into_response(),
            Self::Internal => status(StatusCode::INTERNAL_SERVER_ERROR),
            Self::UpstreamText(text) => {
                (StatusCode::INTERNAL_SERVER_ERROR, Html(text)).into_response()
            }
        }
    }
}

fn internal(_: impl Sized) -> ProviderError {
    ProviderError::Internal
}

async fn key(app: &AppState, name: &'static str) -> ProviderResult<String> {
    let profile = app.clone();
    storage::blocking(move || secrets::active_secret(&profile, name, None))
        .await
        .map_err(internal)?
        .filter(|secret| !secret.is_empty())
        .ok_or(ProviderError::BadRequest)
}

fn decode_text(bytes: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes))
}

async fn request(
    app: &AppState,
    url: &str,
    key: &str,
    body: Option<Bytes>,
) -> ProviderResult<reqwest::Response> {
    let mut authorization = HeaderValue::from_str(&format!("Bearer {key}")).map_err(internal)?;
    authorization.set_sensitive(true);
    let (method, mut headers) = if body.is_some() {
        (Method::POST, headers("application/json"))
    } else {
        (Method::GET, HeaderMap::new())
    };
    headers.insert(header::AUTHORIZATION, authorization);
    let response = app
        .model_http
        .fetch(method, url, headers, body)
        .await
        .map_err(internal)?;
    if response.status().is_success() {
        return Ok(response);
    }
    let bytes = response.bytes().await.map_err(internal)?;
    Err(ProviderError::UpstreamText(
        decode_text(&bytes).into_owned(),
    ))
}

async fn upstream_json(app: &AppState, url: &str, key: &str) -> ProviderResult<Value> {
    let bytes = request(app, url, key, None)
        .await?
        .bytes()
        .await
        .map_err(internal)?;
    serde_json::from_str(&decode_text(&bytes)).map_err(internal)
}

async fn upstream_audio(
    app: &AppState,
    url: &str,
    key: &str,
    input: Value,
) -> ProviderResult<Response> {
    let response = request(app, url, key, Some(json_bytes(&input))).await?;
    let mime = response
        .headers()
        .get(header::CONTENT_TYPE)
        .filter(|value| !value.is_empty())
        .cloned()
        .unwrap_or_else(|| HeaderValue::from_static("audio/mpeg"));
    let bytes = response.bytes().await.map_err(internal)?;
    Ok(([(header::CONTENT_TYPE, mime)], bytes).into_response())
}

fn truthy_or(body: &Value, name: &str, default: Value) -> Value {
    body.get(name)
        .filter(|value| storage::truthy(value))
        .cloned()
        .unwrap_or(default)
}

fn electronhub_input(body: &Value) -> Value {
    let mut input = Map::new();
    for field in ["input", "voice"] {
        if let Some(value) = body.get(field) {
            input.insert(field.into(), value.clone());
        }
    }
    let speed = body
        .get("speed")
        .filter(|value| !value.is_null())
        .cloned()
        .unwrap_or_else(|| json!(1));
    input.insert("speed".into(), speed);
    if let Some(temperature) = body.get("temperature").filter(|value| !value.is_null()) {
        input.insert("temperature".into(), temperature.clone());
    }
    input.insert("model".into(), truthy_or(body, "model", json!("tts-1")));
    input.insert("response_format".into(), json!("mp3"));

    for (name, is_numeric) in [
        ("instructions", false),
        ("speaker_transcript", false),
        ("cfg_scale", true),
        ("cfg_filter_top_k", true),
        ("speech_rate", true),
        ("pitch_adjustment", true),
        ("emotional_style", false),
    ] {
        if let Some(value) = body.get(name).filter(|value| {
            if is_numeric {
                value.is_number()
            } else {
                storage::truthy(value)
            }
        }) {
            input.insert(name.into(), value.clone());
        }
    }

    let dynamic_fields = match body {
        Value::Object(fields) => fields.clone(),
        Value::Array(items) => indexed_fields(items.iter().cloned()),
        _ => Map::new(),
    };
    for (name, value) in dynamic_fields {
        // These keys are predefined or handled by JavaScript's Object prototype setter.
        if name != "temperature" && name != "__proto__" {
            input.entry(name).or_insert(value);
        }
    }
    Value::Object(input)
}

async fn electronhub_voice(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let result = async {
        let key = key(&app, ELECTRONHUB_KEY).await?;
        let body = body.map_or(Value::Null, |Json(body)| body);
        upstream_audio(
            &app,
            "https://api.electronhub.ai/v1/audio/speech",
            &key,
            electronhub_input(&body),
        )
        .await
    }
    .await;
    result.unwrap_or_else(|error| error.response(true))
}

async fn electronhub_models(Profile(app): Profile) -> Response {
    let result: ProviderResult<_> = async {
        let key = key(&app, ELECTRONHUB_KEY).await?;
        let data = upstream_json(&app, "https://api.electronhub.ai/v1/models", &key).await?;
        Ok(Json(
            data["data"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default(),
        )
        .into_response())
    }
    .await;
    result.unwrap_or_else(|error| error.response(true))
}

async fn chutes_voice(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let result = async {
        let key = key(&app, CHUTES_KEY).await?;
        let body = body.map_or(Value::Null, |Json(body)| body);
        let mut input = Map::new();
        if let Some(text) = body.get("input") {
            input.insert("text".into(), text.clone());
        }
        input.insert("voice".into(), truthy_or(&body, "voice", json!("af_heart")));
        input.insert("speed".into(), truthy_or(&body, "speed", json!(1)));
        upstream_audio(
            &app,
            "https://chutes-kokoro.chutes.ai/speak",
            &key,
            Value::Object(input),
        )
        .await
    }
    .await;
    result.unwrap_or_else(|error| error.response(true))
}

async fn chutes_embeddings(Profile(app): Profile) -> Response {
    let result: ProviderResult<_> = async {
        let key = key(&app, CHUTES_KEY).await?;
        let data = upstream_json(
            &app,
            "https://api.chutes.ai/chutes/?template=embedding&include_public=true&limit=999",
            &key,
        )
        .await?;
        let items = data["items"].as_array().ok_or(ProviderError::Internal)?;
        Ok(Json(items).into_response())
    }
    .await;
    result.unwrap_or_else(|error| error.response(false))
}

async fn siliconflow_embeddings(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let result: ProviderResult<_> = async {
        let key = key(&app, "api_key_siliconflow").await?;
        let region = if body.is_some_and(|Json(body)| body["siliconflow_endpoint"] == "cn") {
            "cn"
        } else {
            "com"
        };
        let data = upstream_json(
            &app,
            &format!("https://api.siliconflow.{region}/v1/models?type=text&sub_type=embedding"),
            &key,
        )
        .await?;
        let models = data["data"].as_array().ok_or(ProviderError::Internal)?;
        Ok(Json(models).into_response())
    }
    .await;
    result.unwrap_or_else(|error| error.response(false))
}

fn indexed_fields(items: impl IntoIterator<Item = Value>) -> Map<String, Value> {
    items
        .into_iter()
        .enumerate()
        .map(|(index, item)| (index.to_string(), item))
        .collect()
}

#[derive(Serialize)]
#[serde(untagged)]
enum WorkersModel {
    Fields(Map<String, Value>),
    StringFields(Box<RawValue>),
}

fn workers_string_fields(text: &str) -> ProviderResult<Box<RawValue>> {
    let mut fields = String::from("{");
    for (index, unit) in text.encode_utf16().enumerate() {
        if index != 0 {
            fields.push(',');
        }
        write!(fields, "\"{index}\":").map_err(internal)?;
        if let Some(character) = char::from_u32(u32::from(unit)) {
            fields.push_str(&serde_json::to_string(&character).map_err(internal)?);
        } else {
            // JavaScript string spread splits supplementary characters into individual UTF-16 units.
            write!(fields, "\"\\u{unit:04x}\"").map_err(internal)?;
        }
    }
    fields.push('}');
    RawValue::from_string(fields).map_err(internal)
}

fn workers_model(model: &Value) -> ProviderResult<WorkersModel> {
    let mut fields = match model {
        Value::Null => return Err(ProviderError::Internal),
        Value::Object(fields) => fields.clone(),
        Value::Array(items) => indexed_fields(items.iter().cloned()),
        Value::String(text) => return workers_string_fields(text).map(WorkersModel::StringFields),
        _ => Map::new(),
    };
    if let Some(name) = model.get("name") {
        fields.insert("id".into(), name.clone());
    } else {
        fields.shift_remove("id");
    }
    Ok(WorkersModel::Fields(fields))
}

async fn workers_embeddings(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let result: ProviderResult<_> = async {
        let key = key(&app, "api_key_workers_ai").await?;
        let body = body.map_or(Value::Null, |Json(body)| body);
        let account = body.get("workers_ai_account_id")
            .filter(|value| storage::truthy(value))
            .map(|value| storage::string_coercion(Some(value)))
            .unwrap_or_default();
        let account = account.trim_matches(|ch| matches!(ch,
            '\t'..='\r' | ' ' | '\u{00a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}'
            | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
        ));
        if account.is_empty() {
            return Err(ProviderError::BadRequest);
        }
        let account = encode_uri_component(account);
        let data = upstream_json(&app, &format!("https://api.cloudflare.com/client/v4/accounts/{account}/ai/models/search?task=Text+Embeddings&per_page=100"), &key).await?;
        let models = data["result"].as_array().ok_or(ProviderError::Internal)?;
        Ok(Json(models.iter().map(workers_model).collect::<ProviderResult<Vec<_>>>()?).into_response())
    }.await;
    result.unwrap_or_else(|error| error.response(false))
}
