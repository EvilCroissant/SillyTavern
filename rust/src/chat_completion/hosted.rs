use axum::{
    Json,
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};

use super::{copy_as, custom, source};
use crate::{
    AppState,
    model_compat::{encode_uri_component, json_error},
    storage,
};

pub(super) fn workers_root(body: &Value) -> Option<String> {
    let account = body["workers_ai_account_id"].as_str()?.trim();
    if account.is_empty() {
        return None;
    }
    Some(format!(
        "https://api.cloudflare.com/client/v4/accounts/{}/ai",
        encode_uri_component(account)
    ))
}

pub(super) async fn models(app: &AppState, body: &Value) -> Response {
    let workers = source(body) == "workers_ai";
    let fail = || {
        if workers {
            json_error(StatusCode::INTERNAL_SERVER_ERROR)
        } else {
            Json(json!({"error":true,"data":{"data":[]}})).into_response()
        }
    };
    let category = if workers {
        "api_key_workers_ai"
    } else {
        "api_key_fireworks"
    };
    let Ok(key) = custom::secret(app, category, body["secret_id"].as_str()).await else {
        return fail();
    };
    let url = if workers {
        let Some(root) = workers_root(body) else {
            return json_error(StatusCode::BAD_REQUEST);
        };
        if key.as_deref().is_none_or(str::is_empty) {
            return json_error(StatusCode::BAD_REQUEST);
        }
        format!("{root}/models/search?task=Text+Generation&per_page=1000")
    } else {
        "https://api.fireworks.ai/v1/accounts/fireworks/models?filter=supports_serverless%3Dtrue&pageSize=200".to_owned()
    };
    let mut headers = HeaderMap::new();
    if custom::bearer(&mut headers, key.as_deref().unwrap_or_default()).is_err() {
        return fail();
    }
    let Ok(response) = app.model_http.fetch(Method::GET, &url, headers, None).await else {
        return fail();
    };
    if !response.status().is_success() {
        return if workers {
            json_error(response.status())
        } else {
            fail()
        };
    }
    let Ok(mut data) = response.json::<Value>().await else {
        return fail();
    };
    let models = if workers {
        let mut result = match data.get_mut("result").map(Value::take) {
            Some(Value::Array(models)) => models,
            _ => Vec::new(),
        };
        for model in &mut result {
            if let Some(name) = model.get("name").cloned() {
                model["id"] = name;
            }
        }
        result
    } else {
        fireworks_models(&data["models"])
    };
    Json(json!({"data":models})).into_response()
}

fn fireworks_models(source: &Value) -> Vec<Value> {
    let mut models = Vec::new();
    for model in source.as_array().into_iter().flatten() {
        if !super::positive(&model["contextLength"]) || model["kind"] == "EMBEDDING_MODEL" {
            continue;
        }
        let mut item = Map::new();
        for (name, field) in [
            ("id", "name"),
            ("name", "displayName"),
            ("context_length", "contextLength"),
            ("supports_tools", "supportsTools"),
            ("supports_image_input", "supportsImageInput"),
        ] {
            copy_as(&mut item, name, model, field);
        }
        models.push(Value::Object(item));
    }
    for (name, variant) in [
        ("glm-5p2", "fast"),
        ("kimi-k2p6", "fast"),
        ("kimi-k2p7-code", "fast"),
        ("glm-5p3", "fast"),
        ("kimi-k3", "fast"),
        ("deepseek-v4p1-flash-1017", "ultrafast"),
        ("kimi-k3p1-pro", "ultrafast"),
    ] {
        let id = format!("accounts/fireworks/models/{name}");
        if let Some(mut item) = models.iter().find(|item| item["id"] == id).cloned() {
            item["id"] = json!(format!("accounts/fireworks/routers/{name}-{variant}"));
            item["name"] = json!(format!(
                "{} ({variant})",
                storage::string_coercion(item.get("name"))
            ));
            models.push(item);
        }
    }
    models
}
