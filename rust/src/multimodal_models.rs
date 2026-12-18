use axum::{
    Json, Router,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::IntoResponse,
    routing::post,
};
use serde_json::Value;

use crate::{
    AppState,
    accounts::Profile,
    model_compat::{encode_uri_component, status},
    secrets, storage,
};

#[derive(Clone, Copy)]
enum Provider {
    Aiml,
    Chutes,
    ElectronHub,
    Mistral,
    Moonshot,
    Pollinations,
    WorkersAi,
    Xai,
}

impl Provider {
    fn endpoint(self) -> (&'static str, Option<&'static str>) {
        match self {
            Self::Aiml => ("https://api.aimlapi.com/v1/models", None),
            Self::Chutes => ("https://llm.chutes.ai/v1/models", Some("api_key_chutes")),
            Self::ElectronHub => ("https://api.electronhub.ai/v1/models", None),
            Self::Mistral => (
                "https://api.mistral.ai/v1/models",
                Some("api_key_mistralai"),
            ),
            Self::Moonshot => (
                "https://api.moonshot.ai/v1/models",
                Some("api_key_moonshot"),
            ),
            Self::Pollinations => ("https://gen.pollinations.ai/models", None),
            Self::WorkersAi => (
                "https://api.cloudflare.com/client/v4/accounts",
                Some("api_key_workers_ai"),
            ),
            Self::Xai => ("https://api.x.ai/v1/language-models", Some("api_key_xai")),
        }
    }

    fn models(self, data: &Value) -> Result<Vec<Value>, StatusCode> {
        let list = match self {
            Self::Pollinations => data,
            Self::WorkersAi => &data["result"],
            Self::Xai => &data["models"],
            _ => &data["data"],
        };
        let Some(models) = list.as_array() else {
            return match self {
                Self::Aiml | Self::Pollinations | Self::WorkersAi => Ok(Vec::new()),
                _ => Err(StatusCode::INTERNAL_SERVER_ERROR),
            };
        };
        let name = match self {
            Self::Pollinations | Self::WorkersAi => "name",
            _ => "id",
        };
        let mut selected = Vec::new();
        for model in models {
            if self.supports_images(model)? {
                selected.push(model[name].clone());
            }
        }
        if matches!(self, Self::Xai) && !selected.iter().any(|id| id == "grok-4-0709") {
            selected.push(Value::String("grok-4-0709".to_owned()));
        }
        Ok(selected)
    }

    fn supports_images(self, model: &Value) -> Result<bool, StatusCode> {
        if model.is_null() && !matches!(self, Self::Aiml | Self::Pollinations) {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        match self {
            Self::Aiml => includes(&model["features"], "openai/chat-completion.vision"),
            Self::Chutes | Self::Xai => includes(&model["input_modalities"], "image"),
            Self::ElectronHub => Ok(storage::truthy(&model["metadata"]["vision"])),
            Self::Mistral => Ok(storage::truthy(&model["capabilities"]["vision"])),
            Self::Moonshot => Ok(storage::truthy(&model["supports_image_in"])),
            Self::Pollinations => Ok(model["input_modalities"]
                .as_array()
                .is_some_and(|modalities| modalities.iter().any(|modality| modality == "image"))),
            Self::WorkersAi => {
                if let Some(properties) = model["properties"].as_array() {
                    for property in properties {
                        if property.is_null() {
                            return Err(StatusCode::INTERNAL_SERVER_ERROR);
                        }
                        if property["property_id"] == "vision" && property["value"] == "true" {
                            return Ok(true);
                        }
                    }
                }
                Ok(false)
            }
        }
    }
}

fn includes(value: &Value, target: &str) -> Result<bool, StatusCode> {
    match value {
        Value::Null => Ok(false),
        Value::Array(values) => Ok(values.iter().any(|value| value == target)),
        Value::String(value) => Ok(value.contains(target)),
        _ => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

pub fn routes() -> Router<AppState> {
    use Provider::*;

    let mut router = Router::new();
    for (name, provider) in [
        ("aimlapi", Aiml),
        ("chutes", Chutes),
        ("electronhub", ElectronHub),
        ("mistral", Mistral),
        ("moonshot", Moonshot),
        ("pollinations", Pollinations),
        ("workers_ai", WorkersAi),
        ("xai", Xai),
    ] {
        router = router.route(
            &format!("/api/backends/chat-completions/multimodal-models/{name}"),
            post(
                move |Profile(app): Profile, request: Option<Json<Value>>| async move {
                    match discover(app, provider, request).await {
                        Ok(models) => Json(models).into_response(),
                        Err(code) => status(code),
                    }
                },
            ),
        );
    }
    router
}

async fn discover(
    app: AppState,
    provider: Provider,
    request: Option<Json<Value>>,
) -> Result<Vec<Value>, StatusCode> {
    let (endpoint, secret) = provider.endpoint();
    let mut headers = HeaderMap::new();
    if let Some(secret) = secret {
        let profile = app.clone();
        let key = storage::blocking(move || secrets::active_secret(&profile, secret, None))
            .await
            .map_err(internal)?;
        let Some(key) = key.filter(|key| !key.is_empty()) else {
            return Ok(Vec::new());
        };
        let mut value = HeaderValue::from_str(&format!("Bearer {key}")).map_err(internal)?;
        value.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, value);
    }

    let destination;
    let url = if matches!(provider, Provider::WorkersAi) {
        let Some(account) = request
            .as_ref()
            .and_then(|Json(body)| body.get("workers_ai_account_id"))
            .filter(|account| storage::truthy(account))
        else {
            return Ok(Vec::new());
        };
        let account = storage::string_coercion(Some(account));
        let account = account.trim_matches(|character: char| {
            character == '\u{feff}' || (character.is_whitespace() && character != '\u{0085}')
        });
        if account.is_empty() {
            return Ok(Vec::new());
        }
        destination = format!(
            "{endpoint}/{}/ai/models/search?task=Text+Generation&per_page=1000",
            encode_uri_component(account),
        );
        &destination
    } else {
        endpoint
    };
    let response = app
        .model_http
        .fetch(Method::GET, url, headers, None)
        .await
        .map_err(internal)?;
    if !response.status().is_success() {
        return Ok(Vec::new());
    }
    let bytes = response.bytes().await.map_err(internal)?;
    let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes));
    let data = serde_json::from_str(&text).map_err(internal)?;
    provider.models(&data)
}

fn internal(_: impl Sized) -> StatusCode {
    StatusCode::INTERNAL_SERVER_ERROR
}
