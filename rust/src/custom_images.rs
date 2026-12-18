use crate::{
    AppState,
    accounts::Profile,
    chat_completion::custom,
    files,
    model_compat::{headers, json_bytes, status},
    storage,
};
use axum::{
    Json, Router,
    http::{HeaderMap, Method, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use url::{Position, Url};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/sd/custom-openai/models", post(models))
        .route("/api/sd/custom-openai/generate", post(generate))
}

fn web_url(input: &Value) -> Option<Url> {
    Url::parse(input.as_str()?)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
}

fn failed() -> Response {
    status(StatusCode::INTERNAL_SERVER_ERROR)
}

async fn request(
    app: &AppState,
    endpoint: &Url,
    path: &str,
    body: Option<Value>,
) -> Result<reqwest::Response, Response> {
    let mut headers = if body.is_some() {
        headers("application/json")
    } else {
        HeaderMap::new()
    };
    if let Some(key) = custom::secret(app, "api_key_custom_openai_sd", None)
        .await
        .map_err(|_| failed())?
        .filter(|k| !k.is_empty())
    {
        custom::bearer(&mut headers, &key).map_err(|_| failed())?;
    }
    let url = format!("{}/{path}", endpoint.as_str().trim_end_matches('/'));
    let method = if body.is_some() {
        Method::POST
    } else {
        Method::GET
    };
    app.model_http
        .fetch(method, &url, headers, body.as_ref().map(json_bytes))
        .await
        .map_err(|_| failed())
}

async fn models(Profile(app): Profile, Json(input): Json<Value>) -> Result<Json<Value>, Response> {
    let endpoint = web_url(&input["url"]).ok_or_else(|| status(StatusCode::BAD_REQUEST))?;
    let response = request(&app, &endpoint, "models", None).await?;
    if !response.status().is_success() {
        return Err(failed());
    }
    let body: Value = response.json().await.map_err(|_| failed())?;
    let mut models = Vec::new();
    if storage::truthy(&body["data"]) {
        for model in body["data"].as_array().ok_or_else(failed)? {
            if storage::truthy(&model["type"]) && model["type"] != "image" {
                continue;
            }
            let mut entry = json!({});
            if let Some(id) = model.get("id") {
                entry["value"] = id.clone();
                entry["text"] = id.clone();
            }
            if storage::truthy(&model["name"]) {
                entry["text"] = model["name"].clone();
            }
            models.push(entry);
        }
    }
    Ok(Json(json!({"data":models})))
}

async fn generate(
    Profile(app): Profile,
    Json(mut input): Json<Value>,
) -> Result<Json<Value>, Response> {
    let endpoint = web_url(&input["url"]).ok_or_else(|| status(StatusCode::BAD_REQUEST))?;
    let body = input.as_object_mut().ok_or_else(failed)?;
    body.shift_remove("url");
    if let Some(params) = body.shift_remove("custom_params") {
        custom::merge(body, &params);
    }
    let response = request(&app, &endpoint, "images/generations", Some(input)).await?;
    if !response.status().is_success() {
        let text = response.text().await.map_err(|_| failed())?;
        return Err((StatusCode::INTERNAL_SERVER_ERROR, Html(text)).into_response());
    }
    let result: Value = response.json().await.map_err(|_| failed())?;
    let image = &result["data"][0];
    let bytes = if let Some(data) = image["b64_json"].as_str().filter(|s| !s.is_empty()) {
        files::decode_base64(data).map_err(|_| failed())?
    } else {
        let url = web_url(&image["url"]).ok_or_else(failed)?;
        let same_host = url[Position::BeforeHost..Position::AfterPort]
            == endpoint[Position::BeforeHost..Position::AfterPort];
        let response = if same_host {
            app.model_http
                .fetch(Method::GET, url.as_str(), HeaderMap::new(), None)
                .await
        } else {
            app.model_http.fetch_untrusted(url.as_str()).await
        }
        .map_err(|_| failed())?;
        if !response.status().is_success() {
            return Err(failed());
        }
        response.bytes().await.map_err(|_| failed())?.to_vec()
    };
    let format = if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        "jpg"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "webp"
    } else if bytes.starts_with(b"GIF") {
        "gif"
    } else {
        "png"
    };
    Ok(Json(json!({"format":format,"data":STANDARD.encode(bytes)})))
}
