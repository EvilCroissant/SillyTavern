use axum::{
    Json,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use url::Url;

use crate::{
    AppState,
    model_compat::{
        forward_stream, headers, json_bytes, json_error, parse_failure, select_fields,
        send_json_value, upstream_status_text,
    },
    model_http::FetchError,
    storage,
};

use super::{ConnectionError, custom, openai_reasoning_effort, providers, response_format};

struct Settings {
    base: String,
    deployment: String,
    version: String,
    key: String,
}

impl Settings {
    async fn load(app: &AppState, body: &Value) -> Result<Option<Self>, FetchError> {
        let key = custom::secret(app, "api_key_azure_openai", body["secret_id"].as_str()).await?;
        let Some(key) = key.filter(|key| !key.is_empty()) else {
            return Ok(None);
        };
        if [
            "azure_base_url",
            "azure_deployment_name",
            "azure_api_version",
        ]
        .iter()
        .any(|field| !storage::truthy(&body[*field]))
        {
            return Ok(None);
        }
        Ok(Some(Self {
            base: storage::string_coercion(body.get("azure_base_url")),
            deployment: storage::string_coercion(body.get("azure_deployment_name")),
            version: storage::string_coercion(body.get("azure_api_version")),
            key,
        }))
    }

    fn chat_path(&self) -> String {
        format!("/openai/deployments/{}/chat/completions", self.deployment)
    }

    fn endpoint(&self, path: &str) -> Option<Url> {
        let mut url = Url::options()
            .base_url(Some(&Url::parse(&self.base).ok()?))
            .parse(path)
            .ok()?;
        let mut replaced = false;
        let mut query = Vec::new();
        for (key, value) in url.query_pairs() {
            if key != "api-version" {
                query.push((key.into_owned(), value.into_owned()));
            } else if !replaced {
                query.push((key.into_owned(), self.version.clone()));
                replaced = true;
            }
        }
        if !replaced {
            query.push(("api-version".into(), self.version.clone()));
        }
        url.query_pairs_mut().clear().extend_pairs(query);
        Some(url)
    }

    fn headers(&self, content_type: &'static str, accept: bool) -> Result<HeaderMap, FetchError> {
        let mut headers = headers(content_type);
        custom::insert_header(&mut headers, "api-key", &self.key, true)?;
        if accept {
            headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
        }
        Ok(headers)
    }
}

pub(super) async fn models(app: &AppState, body: &Value) -> Response {
    let settings = match Settings::load(app, body).await {
        Ok(Some(settings)) => settings,
        Ok(None) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": true, "message": "Azure configuration is incomplete."})),
            )
                .into_response();
        }
        Err(_) => return json_error(StatusCode::OK),
    };
    let Some(models) = settings.endpoint("/openai/models") else {
        return json_error(StatusCode::OK);
    };
    let Some(chat) = settings.endpoint(&settings.chat_path()) else {
        return json_error(StatusCode::OK);
    };
    status_probe(app, &settings, &models, &chat)
        .await
        .unwrap_or_else(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": true, "message": "Failed to connect to the Azure endpoint."})),
            )
                .into_response()
        })
}

async fn status_probe(
    app: &AppState,
    settings: &Settings,
    models: &Url,
    chat: &Url,
) -> Result<Response, FetchError> {
    let models = app
        .model_http
        .fetch(
            Method::GET,
            models.as_str(),
            settings.headers("", true)?,
            None,
        )
        .await?;
    let status = models.status();
    if !status.is_success() {
        let message = match status {
            StatusCode::BAD_REQUEST => "API version may be invalid for this resource.".to_owned(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                "Invalid API key or insufficient permissions.".to_owned()
            }
            StatusCode::NOT_FOUND => "Endpoint URL appears incorrect (404).".to_owned(),
            _ => format!(
                "Azure Models endpoint error: {}",
                upstream_status_text(&models)
            ),
        };
        return Ok((status, Json(json!({"error": true, "message": message}))).into_response());
    }
    let probe = json!({
        "messages": [{"role": "user", "content": "Say word Hi"}],
        "stream": false,
        "max_completion_tokens": 5,
    });
    let reply = app
        .model_http
        .fetch(
            Method::POST,
            chat.as_str(),
            settings.headers("application/json", true)?,
            Some(json_bytes(&probe)),
        )
        .await?;
    let model = reply
        .json::<Value>()
        .await
        .ok()
        .and_then(|mut value| value.get_mut("model").map(Value::take))
        .filter(storage::truthy);
    let data = model.map_or_else(Vec::new, |model| vec![json!({"id": model})]);
    Ok(Json(json!({"data": data})).into_response())
}

pub(super) async fn generate(app: &AppState, body: &Value) -> Result<Response, ConnectionError> {
    let Some(settings) = Settings::load(app, body).await? else {
        return Ok((
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": "Azure OpenAI configuration is incomplete. Please provide Base URL, Deployment Name, API Version, and API Key in the connection settings."}})),
        ).into_response());
    };
    let path = settings.chat_path();
    let Some(url) = settings.endpoint(&path) else {
        return Ok(providers::invalid_url(&path, Some(&settings.base)));
    };
    Ok(send_generation(app, &settings, &url, body)
        .await
        .unwrap_or_else(|error| {
            let mut detail = json!({"message": error.message});
            if error.code != "UNKNOWN" {
                detail["type"] = json!("system");
                detail["errno"] = json!(error.code);
                detail["code"] = json!(error.code);
                detail["erroredSysCall"] = json!("connect");
            }
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error": detail})),
            )
                .into_response()
        }))
}

async fn send_generation(
    app: &AppState,
    settings: &Settings,
    url: &Url,
    body: &Value,
) -> Result<Response, FetchError> {
    let mut payload = select_fields(
        body,
        &[
            "messages",
            "temperature",
            "frequency_penalty",
            "presence_penalty",
            "top_p",
            "max_tokens",
            "max_completion_tokens",
            "stream",
            "logit_bias",
            "stop",
            "n",
            "logprobs",
            "seed",
            "tools",
            "tool_choice",
        ],
    );
    if let Some(effort) = openai_reasoning_effort(body) {
        payload.insert("reasoning_effort".into(), effort);
    }
    if storage::truthy(&body["json_schema"]) {
        payload.insert(
            "response_format".into(),
            response_format(&body["json_schema"], false),
        );
    }
    if let Some(logprobs) = body
        .get("logprobs")
        .filter(|value| value.as_f64().is_some_and(|n| n > 0.0))
    {
        payload.insert("top_logprobs".into(), logprobs.clone());
        payload.insert("logprobs".into(), json!(true));
    }

    let mut headers = settings.headers("application/json", false)?;
    let mut payload = Value::Object(payload);
    super::additional::apply(body, &mut payload, &mut headers)?;
    let reply = app
        .model_http
        .fetch(
            Method::POST,
            url.as_str(),
            headers,
            Some(json_bytes(&payload)),
        )
        .await?;
    if storage::truthy(&body["stream"]) {
        return Ok(forward_stream(reply, None).await);
    }
    let status = reply.status();
    if status.is_success() {
        let value = reply.json().await.map_err(parse_failure)?;
        return Ok(send_json_value(value));
    }
    let status_text = upstream_status_text(&reply);
    let text = reply.text().await.map_err(parse_failure)?;
    let error: Value = serde_json::from_str(&text)
        .ok()
        .filter(storage::truthy)
        .unwrap_or_else(|| {
            let message = if status_text.is_empty() {
                "Unknown error occurred"
            } else {
                status_text.as_ref()
            };
            json!({"error": {"message": message}})
        });
    let mut response = send_json_value(error);
    *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    Ok(response)
}
