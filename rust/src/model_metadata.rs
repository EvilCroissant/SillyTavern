use std::cmp::Ordering;

use axum::{
    Json, Router,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::post,
};
use reqwest::Method;
use serde_json::{Map, Value, json};

use crate::{
    AppState,
    accounts::Profile,
    js_locale,
    model_compat::{encode_uri_component, headers, status},
    model_http::FetchError,
    secrets, storage,
};

const OPENROUTER_API: &str = "https://openrouter.ai/api/v1";
use crate::model_compat::nanogpt_api;
const OPENROUTER_KEY: &str = "api_key_openrouter";
const NANO_KEY: &str = "api_key_nanogpt";

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/openrouter/models/providers",
            post(openrouter_providers),
        )
        .route(
            "/api/openrouter/models/multimodal",
            post(openrouter_multimodal),
        )
        .route(
            "/api/openrouter/models/embedding",
            post(openrouter_embedding),
        )
        .route("/api/openrouter/models/image", post(openrouter_images))
        .route("/api/openrouter/credits", post(openrouter_credits))
        .route("/api/nanogpt/models/providers", post(nano_providers))
        .route("/api/nanogpt/credits", post(nano_credits))
        .route("/api/openai/nanogpt/models/embedding", post(nano_embedding))
        .route("/api/sd/nanogpt/models", post(nano_images))
        .route(
            "/api/backends/chat-completions/multimodal-models/nanogpt",
            post(nano_multimodal),
        )
}

enum MetadataError {
    MissingKey,
    InvalidResponse,
    Transport(FetchError),
    Body(reqwest::Error),
}

impl From<FetchError> for MetadataError {
    fn from(error: FetchError) -> Self {
        Self::Transport(error)
    }
}

impl From<reqwest::Error> for MetadataError {
    fn from(error: reqwest::Error) -> Self {
        Self::Body(error)
    }
}

impl IntoResponse for MetadataError {
    fn into_response(self) -> Response {
        match self {
            Self::MissingKey => return status(StatusCode::BAD_REQUEST),
            Self::InvalidResponse => {}
            Self::Transport(error) => eprintln!("Model metadata fetch failed ({})", error.code),
            Self::Body(error) => eprintln!(
                "Could not read model metadata response: {}",
                error.without_url()
            ),
        }
        status(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

type MetadataResult<T> = Result<T, MetadataError>;

async fn key(app: &AppState, provider: &'static str) -> MetadataResult<String> {
    let app = app.clone();
    storage::blocking(move || secrets::active_secret(&app, provider, None))
        .await
        .map_err(|_| MetadataError::InvalidResponse)?
        .filter(|secret| !secret.is_empty())
        .ok_or(MetadataError::MissingKey)
}

fn accept_json() -> HeaderMap {
    HeaderMap::from_iter([(header::ACCEPT, HeaderValue::from_static("application/json"))])
}

fn header_value(value: &str) -> MetadataResult<HeaderValue> {
    HeaderValue::from_str(value).map_err(|_| MetadataError::InvalidResponse)
}

async fn openrouter_providers(
    Profile(app): Profile,
    body: Option<Json<Value>>,
) -> MetadataResult<Json<Value>> {
    let Json(body) = body.ok_or(MetadataError::InvalidResponse)?;
    let model = storage::string_coercion(body.get("model"));
    let response = app
        .model_http
        .fetch(
            Method::GET,
            &format!("{OPENROUTER_API}/models/{model}/endpoints"),
            accept_json(),
            None,
        )
        .await?;
    if !response.status().is_success() {
        return Ok(Json(json!([])));
    }
    let data: Value = response.json().await?;
    let endpoints = &data["data"]["endpoints"];
    if !storage::truthy(endpoints) {
        return Ok(Json(json!([])));
    }
    let providers = endpoints
        .as_array()
        .ok_or(MetadataError::InvalidResponse)?
        .iter()
        .map(|endpoint| {
            if endpoint.is_null() {
                Err(MetadataError::InvalidResponse)
            } else {
                Ok(endpoint["provider_name"].clone())
            }
        })
        .collect::<MetadataResult<Vec<_>>>()?;
    Ok(Json(Value::Array(providers)))
}

enum OpenRouterModels {
    Multimodal,
    Embedding,
    Image,
}

impl OpenRouterModels {
    fn modalities(&self) -> (&'static str, &'static str) {
        match self {
            Self::Multimodal => ("image", "text"),
            Self::Embedding => ("text", "embeddings"),
            Self::Image => ("text", "image"),
        }
    }

    fn response_item(&self, model: &Value) -> Value {
        match self {
            Self::Multimodal => model["id"].clone(),
            Self::Embedding => map_fields(model, &[("id", "id"), ("name", "name")]),
            Self::Image => {
                let label = if storage::truthy(&model["name"]) {
                    "name"
                } else {
                    "id"
                };
                map_fields(model, &[("value", "id"), ("text", label)])
            }
        }
    }
}

async fn openrouter_multimodal(Profile(app): Profile) -> MetadataResult<Json<Value>> {
    openrouter_models(&app, OpenRouterModels::Multimodal).await
}

async fn openrouter_embedding(Profile(app): Profile) -> MetadataResult<Json<Value>> {
    openrouter_models(&app, OpenRouterModels::Embedding).await
}

async fn openrouter_images(Profile(app): Profile) -> MetadataResult<Json<Value>> {
    openrouter_models(&app, OpenRouterModels::Image).await
}

async fn openrouter_models(app: &AppState, kind: OpenRouterModels) -> MetadataResult<Json<Value>> {
    let (input, output) = kind.modalities();
    let response = app
        .model_http
        .fetch(
            Method::GET,
            &format!("{OPENROUTER_API}/models?output_modalities={output}"),
            accept_json(),
            None,
        )
        .await?;
    if !response.status().is_success() {
        return Ok(Json(json!([])));
    }
    let data: Value = response.json().await?;
    let mut models: Vec<&Value> = data["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|model| {
            let architecture = &model["architecture"];
            has_modality(&architecture["input_modalities"], input)
                && has_modality(&architecture["output_modalities"], output)
        })
        .collect();
    if models
        .iter()
        .filter(|model| storage::truthy(&model["id"]))
        .count()
        > 1
        && models
            .iter()
            .any(|model| storage::truthy(&model["id"]) && !model["id"].is_string())
    {
        return Err(MetadataError::InvalidResponse);
    }
    models.sort_by(
        |left, right| match (left["id"].as_str(), right["id"].as_str()) {
            (Some(left), Some(right)) if !left.is_empty() && !right.is_empty() => {
                js_locale::compare(left, right)
            }
            _ => Ordering::Equal,
        },
    );
    Ok(Json(Value::Array(
        models
            .into_iter()
            .map(|model| kind.response_item(model))
            .collect(),
    )))
}

fn has_modality(modalities: &Value, kind: &str) -> bool {
    modalities
        .as_array()
        .is_some_and(|items| items.iter().any(|item| item == kind))
}

fn map_fields(model: &Value, fields: &[(&str, &str)]) -> Value {
    Value::Object(
        fields
            .iter()
            .filter_map(|(target, source)| {
                model
                    .get(source)
                    .map(|value| ((*target).to_owned(), value.clone()))
            })
            .collect::<Map<_, _>>(),
    )
}

async fn openrouter_credits(Profile(app): Profile) -> MetadataResult<Json<Value>> {
    let key = key(&app, OPENROUTER_KEY).await?;
    let mut headers = accept_json();
    headers.insert(
        header::AUTHORIZATION,
        header_value(&format!("Bearer {key}"))?,
    );
    let response = app
        .model_http
        .fetch(
            Method::GET,
            &format!("{OPENROUTER_API}/credits"),
            headers,
            None,
        )
        .await?;
    let data = successful_json(response).await?;
    if data.is_null() {
        return Err(MetadataError::InvalidResponse);
    }
    let total_credits = data["data"]
        .get("total_credits")
        .filter(|value| !value.is_null())
        .cloned()
        .unwrap_or(json!(0));
    let total_usage = data["data"]
        .get("total_usage")
        .filter(|value| !value.is_null())
        .cloned()
        .unwrap_or(json!(0));
    let remaining = storage::number_coercion(Some(&total_credits))
        - storage::number_coercion(Some(&total_usage));
    Ok(Json(
        json!({"remaining": remaining, "total_credits": total_credits, "total_usage": total_usage}),
    ))
}

async fn nano_providers(
    Profile(app): Profile,
    body: Option<Json<Value>>,
) -> MetadataResult<Response> {
    let Json(body) = body.ok_or(MetadataError::InvalidResponse)?;
    let fallback = || Json(json!({"supportsProviderSelection": false, "providers": []}));
    if !storage::truthy(&body["model"]) {
        return Ok((StatusCode::BAD_REQUEST, fallback()).into_response());
    }
    let model = encode_uri_component(&storage::string_coercion(body.get("model")));
    let response = app
        .model_http
        .fetch(
            Method::GET,
            &format!("{}/models/{model}/providers", nanogpt_api(&app)),
            accept_json(),
            None,
        )
        .await?;
    if !response.status().is_success() {
        return Ok(fallback().into_response());
    }
    let data: Value = response.json().await?;
    let providers = data["providers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|provider| provider["available"] != false)
        .map(|provider| {
            if provider.is_null() {
                Err(MetadataError::InvalidResponse)
            } else {
                Ok(provider["provider"].clone())
            }
        })
        .collect::<MetadataResult<Vec<_>>>()?;
    let providers: Vec<_> = providers.into_iter().filter(storage::truthy).collect();
    Ok(Json(json!({
        "supportsProviderSelection": storage::truthy(&data["supportsProviderSelection"]),
        "providers": providers,
    }))
    .into_response())
}

async fn nano_multimodal(Profile(app): Profile) -> MetadataResult<Json<Value>> {
    let response = app
        .model_http
        .fetch(
            Method::GET,
            &format!("{}/v1/models?detailed=true", nanogpt_api(&app)),
            HeaderMap::new(),
            None,
        )
        .await?;
    if !response.status().is_success() {
        return Ok(Json(json!([])));
    }
    let data: Value = response.json().await?;
    let models: Vec<_> = data["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|model| storage::truthy(&model["capabilities"]["vision"]))
        .map(|model| model["id"].clone())
        .collect();
    Ok(Json(json!(models)))
}

async fn nano_embedding(Profile(app): Profile) -> MetadataResult<Response> {
    let key = key(&app, NANO_KEY).await?;
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        header_value(&format!("Bearer {key}"))?,
    );
    headers.insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static("identity"),
    );
    let response = app
        .model_http
        .fetch(
            Method::GET,
            &format!("{}/v1/embedding-models", nanogpt_api(&app)),
            headers,
            None,
        )
        .await?;
    if !response.status().is_success() {
        return Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            Html(response.text().await?),
        )
            .into_response());
    }
    let data: Value = response.json().await?;
    let models = data["data"]
        .as_array()
        .ok_or(MetadataError::InvalidResponse)?;
    Ok(Json(models).into_response())
}

async fn nano_images(Profile(app): Profile) -> MetadataResult<Json<Value>> {
    let key = key(&app, NANO_KEY).await?;
    let mut headers = headers("application/json");
    headers.insert("x-api-key", header_value(&key)?);
    let response = app
        .model_http
        .fetch(
            Method::GET,
            &format!("{}/models", nanogpt_api(&app)),
            headers,
            None,
        )
        .await?;
    let data = successful_json(response).await?;
    let models = match &data["models"]["image"] {
        Value::Object(models) => {
            let mut items: Vec<_> = models.iter().collect();
            // Object.values lists array-index keys before other keys.
            items.sort_by_key(|(name, _)| {
                name.parse::<u32>()
                    .ok()
                    .filter(|value| *value != u32::MAX && value.to_string() == **name)
                    .unwrap_or(u32::MAX)
            });
            items.into_iter().map(|(_, value)| value).collect()
        }
        Value::Array(models) => models.iter().collect::<Vec<_>>(),
        _ => return Err(MetadataError::InvalidResponse),
    };
    let models = models
        .into_iter()
        .map(|model| {
            if model.is_null() {
                Err(MetadataError::InvalidResponse)
            } else {
                Ok(map_fields(model, &[("value", "model"), ("text", "name")]))
            }
        })
        .collect::<MetadataResult<Vec<_>>>()?;
    Ok(Json(Value::Array(models)))
}

async fn successful_json(response: reqwest::Response) -> MetadataResult<Value> {
    if !response.status().is_success() {
        return Err(MetadataError::InvalidResponse);
    }
    Ok(response.json().await?)
}

async fn nano_credits(Profile(app): Profile) -> MetadataResult<Json<Value>> {
    let key = key(&app, NANO_KEY).await?;
    let mut headers = accept_json();
    headers.insert("x-api-key", header_value(&key)?);
    let balance_url = format!("{}/check-balance", nanogpt_api(&app));
    let usage_url = format!("{}/subscription/v1/usage", nanogpt_api(&app));
    let (balance, usage) = tokio::join!(
        app.model_http
            .fetch(Method::POST, &balance_url, headers.clone(), None),
        app.model_http.fetch(Method::GET, &usage_url, headers, None),
    );
    let balance = successful_json(balance?).await?;
    if balance.is_null() {
        return Err(MetadataError::InvalidResponse);
    }
    let subscription = match usage {
        Ok(response) if response.status().is_success() => {
            nano_subscription(response.json().await?)?
        }
        _ => Value::Null,
    };
    Ok(Json(json!({
        "usd_balance": finite_number(balance.get("usd_balance")),
        "nano_balance": finite_number(balance.get("nano_balance")),
        "subscription": subscription,
    })))
}

fn nano_subscription(data: Value) -> MetadataResult<Value> {
    if data.is_null() {
        return Err(MetadataError::InvalidResponse);
    }
    if !storage::truthy(&data["active"]) {
        return Ok(Value::Null);
    }
    let string_or_empty = |value: &Value| {
        if storage::truthy(value) {
            storage::string_coercion(Some(value))
        } else {
            String::new()
        }
    };
    let limits = &data["limits"];
    Ok(json!({
        "active": true,
        "state": string_or_empty(&data["state"]),
        "allowOverage": storage::truthy(&data["allowOverage"]),
        "period": {"currentPeriodEnd": string_or_empty(&data["period"]["currentPeriodEnd"])},
        "limits": {
            "weeklyInputTokens": finite_number(limits.get("weeklyInputTokens")),
            "dailyInputTokens": finite_number(limits.get("dailyInputTokens")),
            "dailyImages": finite_number(limits.get("dailyImages")),
        },
        "weekly_tokens": normalize_usage(&data["weeklyInputTokens"]),
        "daily_tokens": normalize_usage(&data["dailyInputTokens"]),
        "daily_images": normalize_usage(&data["dailyImages"]),
    }))
}

fn normalize_usage(usage: &Value) -> Value {
    if !usage.is_object() && !usage.is_array() {
        return Value::Null;
    }
    json!({
        "used": finite_number(usage.get("used")),
        "remaining": finite_number(usage.get("remaining")),
        "percentUsed": finite_number(usage.get("percentUsed")),
        "resetAt": finite_number(usage.get("resetAt")),
    })
}

fn finite_number(value: Option<&Value>) -> f64 {
    let number = storage::number_coercion(value);
    if number.is_finite() { number } else { 0.0 }
}
