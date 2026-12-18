use axum::{
    Json,
    http::{HeaderMap, Method, StatusCode},
    response::{Html, IntoResponse, Response},
};
use serde_json::{Map, Value, json};
use url::Url;

use crate::{
    AppState,
    accounts::Profile,
    catalog,
    model_compat::{
        headers, json_bytes, parse_failure, provider_headers, status, trim_v1, trimmed,
    },
    model_http::FetchError,
    storage,
};

use super::{
    add_referrer, copy, copy_as, custom,
    custom::{ManagedAuth, bearer, secret},
    redact,
};

pub async fn caption(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    let managed = if body["api"] == "custom" {
        match custom::resolve(&app, &body, &body["server_url"]).await {
            Ok(auth) => auth,
            Err(error) => return error.into_response(),
        }
    } else {
        None
    };
    caption_response(&app, &body, managed.as_ref())
        .await
        .unwrap_or_else(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("Internal server error"),
            )
                .into_response()
        })
}

async fn caption_response(
    app: &AppState,
    body: &Value,
    managed: Option<&ManagedAuth>,
) -> Result<Response, FetchError> {
    let kind = body["api"].as_str().unwrap_or_default();
    let reverse = storage::truthy(&body["reverse_proxy"]);
    let anonymous = body["pollinations_endpoint"] == "anonymous";
    let supports_proxy = matches!(kind, "openai" | "xai" | "mistral" | "moonshot" | "zai");
    let key = if managed.is_some() {
        String::new()
    } else if supports_proxy && reverse {
        trimmed(&body["proxy_password"])
    } else if kind == "pollinations" && anonymous {
        "anonymous".to_owned()
    } else if matches!(
        kind,
        "openai"
            | "openrouter"
            | "custom"
            | "ooba"
            | "koboldcpp"
            | "llamacpp"
            | "vllm"
            | "aimlapi"
            | "groq"
            | "cohere"
            | "moonshot"
            | "nanogpt"
            | "chutes"
            | "electronhub"
            | "zai"
            | "xai"
            | "mistral"
            | "pollinations"
            | "workers_ai"
    ) {
        let kind = if kind == "mistral" { "mistralai" } else { kind };
        secret(app, &format!("api_key_{kind}"), None)
            .await?
            .unwrap_or_default()
    } else if reverse {
        trimmed(&body["proxy_password"])
    } else {
        String::new()
    };
    if key.is_empty()
        && !reverse
        && !matches!(kind, "custom" | "ooba" | "koboldcpp" | "vllm" | "llamacpp")
    {
        return Ok(status(StatusCode::BAD_REQUEST));
    }
    let fixed_default = match kind {
        "openrouter" => "https://openrouter.ai/api/v1/chat/completions",
        "openai" => "https://api.openai.com/v1/chat/completions",
        _ => "",
    };
    let base = if reverse {
        format!(
            "{}/chat/completions",
            storage::string_coercion(body.get("reverse_proxy"))
        )
    } else {
        fixed_default.to_owned()
    };
    let url = match kind {
        "custom" => {
            let endpoint = managed.map_or_else(
                || storage::string_coercion(body.get("server_url")),
                |auth| auth.endpoint.clone(),
            );
            format!("{endpoint}/chat/completions")
        }
        "koboldcpp" | "vllm" | "llamacpp" | "ooba" => {
            format!(
                "{}/v1/chat/completions",
                trim_v1(&trimmed(&body["server_url"]))
            )
        }
        "aimlapi" => "https://api.aimlapi.com/v1/chat/completions".into(),
        "groq" => "https://api.groq.com/openai/v1/chat/completions".into(),
        "mistral" => "https://api.mistral.ai/v1/chat/completions".into(),
        "cohere" => "https://api.cohere.ai/v2/chat".into(),
        "xai" => "https://api.x.ai/v1/chat/completions".into(),
        "pollinations" if anonymous => "https://text.pollinations.ai/v1/chat/completions".into(),
        "pollinations" => "https://gen.pollinations.ai/v1/chat/completions".into(),
        "moonshot" if !reverse => "https://api.moonshot.ai/v1/chat/completions".into(),
        "nanogpt" => "https://nano-gpt.com/api/v1/chat/completions".into(),
        "chutes" => "https://llm.chutes.ai/v1/chat/completions".into(),
        "electronhub" => "https://api.electronhub.ai/v1/chat/completions".into(),
        "zai" if !reverse && body["zai_endpoint"] == "coding" => {
            "https://api.z.ai/api/coding/paas/v4/chat/completions".into()
        }
        "zai" if !reverse => "https://api.z.ai/api/paas/v4/chat/completions".into(),
        "workers_ai" => {
            let account = trimmed(&body["workers_ai_account_id"]);
            let account = account.trim();
            if account.is_empty() {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error":"Cloudflare Workers AI Account ID is required"})),
                )
                    .into_response());
            }
            let mut url = Url::parse("https://api.cloudflare.com/client/v4/accounts")
                .expect("Cloudflare URL");
            url.path_segments_mut()
                .expect("Cloudflare URL path")
                .extend([account, "ai", "v1", "chat", "completions"]);
            url.to_string()
        }
        _ => base,
    };
    let request = caption_body(app, body, kind)?;
    let mut headers = headers("application/json");
    if managed.is_none() {
        bearer(&mut headers, &key)?;
    }
    if matches!(kind, "openrouter" | "aimlapi") {
        add_referrer(&mut headers);
    }
    if kind == "custom" {
        custom::merge_headers(&mut headers, &body["custom_include_headers"])?;
    }
    let backend = if managed.is_none() {
        body["api_type"].as_str().unwrap_or_default()
    } else {
        ""
    };
    let mut headers: HeaderMap =
        provider_headers(app, backend, &url, body["secret_id"].as_str(), headers).await?;
    if let Some(auth) = managed {
        auth.insert(&mut headers)?;
    }
    let reply = app
        .model_http
        .fetch_with_redirect(
            Method::POST,
            &url,
            headers,
            Some(json_bytes(&Value::Object(request))),
            managed.is_none_or(|auth| !auth.has_key()),
        )
        .await?;
    if !reply.status().is_success() {
        let text = redact(managed, reply.text().await.map_err(parse_failure)?);
        return Ok((StatusCode::INTERNAL_SERVER_ERROR, Html(text)).into_response());
    }
    let data: Value = reply.json().await.map_err(parse_failure)?;
    let text = data["choices"][0]["message"]
        .get("content")
        .filter(|value| !value.is_null())
        .unwrap_or(&data["message"]["content"][0]["text"]);
    if !storage::truthy(text) {
        return Ok((StatusCode::INTERNAL_SERVER_ERROR, Html("No caption found")).into_response());
    }
    Ok(Json(json!({"caption": text})).into_response())
}

fn caption_body(
    app: &AppState,
    body: &Value,
    kind: &str,
) -> Result<Map<String, Value>, FetchError> {
    let mut text = Map::from_iter([("type".into(), json!("text"))]);
    copy_as(&mut text, "text", body, "prompt");
    let mut image = Map::new();
    copy_as(&mut image, "url", body, "image");
    let inline_video = kind == "zai"
        && body["image"].as_str().is_some_and(|data| {
            let Some((format, _)) = data
                .strip_prefix("data:video/")
                .and_then(|data| data.split_once(";base64,"))
            else {
                return false;
            };
            !format.is_empty()
                && format
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        });
    let media = if inline_video {
        json!({"type":"video_url", "video_url": image})
    } else {
        json!({"type": "image_url", "image_url": image})
    };
    let mut payload = Map::new();
    copy(&mut payload, body, "model");
    payload.insert(
        "messages".into(),
        json!([{"role": "user", "content": [Value::Object(text), media]}]),
    );
    match kind {
        "custom" => custom::merge(&mut payload, &body["custom_include_body"]),
        "ooba" => {
            payload.insert("temperature".into(), json!(0.1));
        }
        "zai" => {
            payload.insert("max_tokens".into(), json!(4096));
        }
        "pollinations" => {
            payload.insert("seed".into(), json!(uuid::Uuid::new_v4().as_u128() as u32));
        }
        _ => {}
    }
    let system = catalog::config_json(&app.config, "openai.captionSystemPrompt", Value::Null);
    if storage::truthy(&system) {
        let Some(messages) = payload.get_mut("messages").and_then(Value::as_array_mut) else {
            return Err(FetchError::unknown(
                "body.messages.unshift is not a function",
            ));
        };
        let role = if kind == "groq" { "user" } else { "system" };
        messages.insert(0, json!({"role": role, "content": system}));
    }
    if kind == "custom" {
        custom::exclude(&mut payload, &body["custom_exclude_body"]);
    }
    Ok(payload)
}
