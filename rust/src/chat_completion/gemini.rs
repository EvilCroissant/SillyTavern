mod config;
mod media;
mod prompt;
mod vertex;

use std::collections::HashSet;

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
        forward_stream, headers, json_bytes, json_error, parse_failure, send_json_value,
    },
    model_http::FetchError,
    storage,
};

use super::{ConnectionError, copy_as, custom, providers};

pub(super) use media::routes as media_routes;

const STUDIO_ROOT: &str = "https://generativelanguage.googleapis.com";
const VERTEX_ROOT: &str = "https://us-central1-aiplatform.googleapis.com";

pub(crate) async fn vector_endpoint(
    app: &AppState,
    body: &Value,
    model: &str,
    operation: &str,
) -> Result<(String, HeaderMap), FetchError> {
    let endpoint = media_endpoint(app, body, model, operation).await?;
    Ok((endpoint.url, endpoint.headers))
}

fn safety(vertex: bool) -> Vec<Value> {
    let categories = [
        "HARASSMENT",
        "HATE_SPEECH",
        "SEXUALLY_EXPLICIT",
        "DANGEROUS_CONTENT",
        "CIVIC_INTEGRITY",
        "IMAGE_HATE",
        "IMAGE_DANGEROUS_CONTENT",
        "IMAGE_HARASSMENT",
        "IMAGE_SEXUALLY_EXPLICIT",
        "JAILBREAK",
    ];
    let count = if vertex { categories.len() } else { 5 };
    categories[..count]
        .iter()
        .map(
            |category| json!({"category": format!("HARM_CATEGORY_{category}"), "threshold": "OFF"}),
        )
        .collect()
}

fn root(body: &Value, vertex: bool) -> String {
    body.get("reverse_proxy")
        .filter(|proxy| storage::truthy(proxy))
        .map(|proxy| storage::string_coercion(Some(proxy)))
        .unwrap_or_else(|| if vertex { VERTEX_ROOT } else { STUDIO_ROOT }.to_owned())
}

fn version(app: &AppState) -> String {
    storage::string_coercion(Some(&catalog::config_json(
        &app.config,
        "gemini.apiVersion",
        json!("v1beta"),
    )))
}

fn without_trailing_slash(url: &str) -> &str {
    url.strip_suffix('/').unwrap_or(url)
}

struct MediaEndpoint {
    url: String,
    headers: HeaderMap,
    studio_base: Option<String>,
}

async fn media_endpoint(
    app: &AppState,
    body: &Value,
    model: &str,
    operation: &str,
) -> Result<MediaEndpoint, FetchError> {
    let is_vertex = body["api"] == "vertexai";
    let action = format!("{model}:{operation}");
    let root = root(body, is_vertex);
    let base = without_trailing_slash(&root);
    if is_vertex {
        if !vertex::valid_region(body) {
            return Err(FetchError::unknown("Vertex AI region is not valid."));
        }
        let auth = vertex::Auth::load(app, body).await?;
        let (url, headers) = auth.endpoint(app, body, base, &action, false, true).await?;
        Ok(MediaEndpoint {
            url,
            headers,
            studio_base: None,
        })
    } else {
        let key = studio_key(app, body, true).await?;
        let mut headers = headers("application/json");
        custom::insert_header(&mut headers, "x-goog-api-key", &key, true)?;
        let base = format!("{base}/{}", version(app));
        Ok(MediaEndpoint {
            url: format!("{base}/models/{action}"),
            headers,
            studio_base: Some(base),
        })
    }
}

async fn studio_key(app: &AppState, body: &Value, caption: bool) -> Result<String, FetchError> {
    if storage::truthy(&body["reverse_proxy"]) {
        return Ok(storage::string_coercion(body.get("proxy_password")));
    }
    let id = if caption {
        None
    } else {
        body["secret_id"].as_str()
    };
    Ok(custom::secret(app, "api_key_makersuite", id)
        .await?
        .unwrap_or_default())
}

pub(super) async fn models(app: &AppState, body: &Value) -> Response {
    let reverse = storage::truthy(&body["reverse_proxy"]);
    let keyless_proxy = reverse && !storage::truthy(&body["proxy_password"]);
    let key = match studio_key(app, body, false).await {
        Ok(key) => key,
        Err(_) => return json_error(StatusCode::OK),
    };
    if !reverse && key.is_empty() {
        return json_error(StatusCode::BAD_REQUEST);
    }
    let root = root(body, false);
    let mut url = format!("{}/{}/models", without_trailing_slash(&root), version(app));
    if !keyless_proxy {
        url.push_str("?key=");
        url.push_str(&key);
    }
    match fetch_models(app, &url).await {
        Ok(data) => Json(json!({"data": data})).into_response(),
        Err(_) => {
            Json(json!({"error": true, "bypass": true, "data": {"data": []}})).into_response()
        }
    }
}

async fn fetch_models(app: &AppState, url: &str) -> Result<Vec<Value>, FetchError> {
    let mut url = Url::parse(url).map_err(|_| FetchError::unknown("Invalid Google models URL"))?;
    let mut query = Vec::new();
    let mut size_set = false;
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "pageToken" => {}
            "pageSize" if !size_set => {
                query.push((key.into_owned(), "1000".to_owned()));
                size_set = true;
            }
            "pageSize" => {}
            _ => query.push((key.into_owned(), value.into_owned())),
        }
    }
    if !size_set {
        query.push(("pageSize".into(), "1000".into()));
    }
    url.query_pairs_mut().clear().extend_pairs(query);
    let mut page_url = url.clone();
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    loop {
        let response = app
            .model_http
            .fetch(Method::GET, page_url.as_str(), HeaderMap::new(), None)
            .await?;
        if !response.status().is_success() {
            return Err(FetchError::unknown(
                "Google models endpoint returned an HTTP failure",
            ));
        }
        let mut page: Value = response.json().await.map_err(parse_failure)?;
        let Some(Value::Array(mut items)) = page.get_mut("models").map(Value::take) else {
            return Err(FetchError::unknown("Invalid Google models field"));
        };
        models.append(&mut items);
        let token = match page.get("nextPageToken") {
            None => break,
            Some(Value::String(token)) if token.is_empty() => break,
            Some(Value::String(token)) => token,
            _ => return Err(FetchError::unknown("Invalid Google models page token")),
        };
        if !seen.insert(token.clone()) {
            return Err(FetchError::unknown("Repeated Google models page token"));
        }
        page_url = url.clone();
        page_url.query_pairs_mut().append_pair("pageToken", token);
    }
    models.into_iter().filter_map(select_model).collect()
}

fn select_model(mut model: Value) -> Option<Result<Value, FetchError>> {
    let supported = match model.get("supportedGenerationMethods") {
        None | Some(Value::Null) => false,
        Some(Value::Array(methods)) => methods.iter().any(|method| method == "generateContent"),
        Some(Value::String(methods)) => methods.contains("generateContent"),
        Some(_) => return Some(Err(FetchError::unknown("Invalid Google model methods"))),
    };
    if !supported {
        return None;
    }
    let Some(name) = model["name"].as_str() else {
        return Some(Err(FetchError::unknown("Invalid Google model name")));
    };
    model["id"] = json!(name.replacen("models/", "", 1));
    Some(Ok(model))
}

pub(super) async fn generate(app: &AppState, mut body: Value) -> Result<Response, ConnectionError> {
    let is_vertex = body["chat_completion_source"] == "vertexai";
    let base = root(&body, is_vertex);
    let Ok(url) = Url::parse(&base) else {
        return Ok(providers::invalid_url(&base, None));
    };
    let base = without_trailing_slash(url.as_str());
    let vertex_auth = if is_vertex {
        match vertex::Auth::load(app, &body).await {
            Ok(auth) => Some(auth),
            Err(error) => {
                return Ok((
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": true, "message": error.message})),
                )
                    .into_response());
            }
        }
    } else {
        None
    };
    let key = if is_vertex {
        String::new()
    } else {
        studio_key(app, &body, false).await?
    };
    if !is_vertex && !storage::truthy(&body["reverse_proxy"]) && key.is_empty() {
        return Err(ConnectionError::Missing);
    }
    let model = storage::string_coercion(body.get("model"));
    let stream = storage::truthy(&body["stream"]);
    let mut payload = config::payload(app, &mut body, &model, is_vertex)?;
    let action = if stream {
        "streamGenerateContent"
    } else {
        "generateContent"
    };
    let action = format!("{model}:{action}");
    let (url, mut headers) = if let Some(auth) = vertex_auth {
        if !vertex::valid_region(&body) {
            return Ok(json_error(StatusCode::BAD_REQUEST));
        }
        match auth
            .endpoint(app, &body, base, &action, stream, false)
            .await
        {
            Ok(connection) => connection,
            Err(_) if matches!(auth, vertex::Auth::Service(_)) => {
                return Ok(json_error(StatusCode::BAD_REQUEST));
            }
            Err(_) => return Ok(json_error(StatusCode::INTERNAL_SERVER_ERROR)),
        }
    } else {
        let stream_parameter = if stream { "&alt=sse" } else { "" };
        (
            format!(
                "{base}/{}/models/{action}?key={key}{stream_parameter}",
                version(app)
            ),
            headers("application/json"),
        )
    };
    super::additional::apply(&body, &mut payload, &mut headers)?;
    Ok(
        send_generation(app, &url, headers, payload, stream, is_vertex)
            .await
            .unwrap_or_else(|_| json_error(StatusCode::INTERNAL_SERVER_ERROR)),
    )
}

async fn send_generation(
    app: &AppState,
    url: &str,
    headers: HeaderMap,
    payload: Value,
    stream: bool,
    vertex: bool,
) -> Result<Response, FetchError> {
    let reply = app
        .model_http
        .fetch(Method::POST, url, headers, Some(json_bytes(&payload)))
        .await?;
    if stream {
        return Ok(forward_stream(reply, None).await);
    }
    if !reply.status().is_success() {
        let text = reply.text().await.map_err(parse_failure)?;
        let error: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let mut response = if error.is_null() {
            json_error(StatusCode::INTERNAL_SERVER_ERROR)
        } else {
            send_json_value(error)
        };
        *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
        return Ok(response);
    }
    candidates(reply.json().await.map_err(parse_failure)?, vertex)
}

fn candidates(reply: Value, vertex: bool) -> Result<Response, FetchError> {
    let name = if vertex {
        "Google Vertex AI"
    } else {
        "Google AI Studio"
    };
    let candidates = &reply["candidates"];
    if !storage::truthy(candidates) || candidates.as_array().is_some_and(Vec::is_empty) {
        let mut message = format!("{name} API returned no candidate");
        if let Some(reason) = reply
            .pointer("/promptFeedback/blockReason")
            .filter(|reason| storage::truthy(reason))
        {
            message.push_str("\nPrompt was blocked due to : ");
            message.push_str(&storage::string_coercion(Some(reason)));
        }
        return Ok(Json(json!({"error": {"message": message}})).into_response());
    }
    let candidate = candidates
        .get(0)
        .or_else(|| candidates.get("0"))
        .filter(|candidate| !candidate.is_null())
        .ok_or_else(|| FetchError::unknown("Invalid Google candidate"))?;
    let metadata = candidate_parts(&candidate["content"])?.unwrap_or_default();
    if metadata.iter().any(Value::is_null) {
        return Err(FetchError::unknown("Invalid Google candidate part"));
    }
    let multimodal = metadata
        .iter()
        .any(|part| storage::truthy(&part["functionCall"]) || storage::truthy(&part["inlineData"]));
    let content = candidate
        .get("content")
        .filter(|content| !content.is_null())
        .or_else(|| candidate.get("output"));
    let response_text = match content {
        Some(Value::String(value)) => Some(value.clone()),
        Some(value) => candidate_parts(value)?.map(|parts| {
            parts
                .iter()
                .filter(|part| !storage::truthy(&part["thought"]))
                .map(|part| {
                    part.get("text")
                        .filter(|text| !text.is_null())
                        .map(|text| storage::string_coercion(Some(text)))
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
                .join("\n\n")
        }),
        None => None,
    };
    if response_text.as_deref().is_none_or(str::is_empty) && !multimodal {
        return Ok(
            Json(json!({"error": {"message": format!("{name} Candidate text empty")}}))
                .into_response(),
        );
    }
    let mut result = json!({"choices": [{"message": {}}]});
    if let Some(text) = response_text {
        result["choices"][0]["message"]["content"] = json!(text);
    }
    if let Some(content) = content {
        result["responseContent"] = content.clone();
    }
    Ok(Json(result).into_response())
}

fn candidate_parts(content: &Value) -> Result<Option<&[Value]>, FetchError> {
    match &content["parts"] {
        Value::Null => Ok(None),
        Value::Array(parts) => Ok(Some(parts)),
        _ => Err(FetchError::unknown("Invalid Google candidate parts")),
    }
}

pub async fn caption(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    caption_result(&app, &body).await.unwrap_or_else(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Html("Internal server error"),
        )
            .into_response()
    })
}

async fn caption_result(app: &AppState, body: &Value) -> Result<Response, FetchError> {
    let image = body["image"]
        .as_str()
        .ok_or_else(|| FetchError::unknown("Invalid image data"))?;
    let mime = image
        .split(';')
        .next()
        .and_then(|prefix| prefix.split(':').nth(1));
    let data = image.split(',').nth(1);
    let model = body
        .get("model")
        .filter(|model| storage::truthy(model))
        .map(|model| storage::string_coercion(Some(model)))
        .unwrap_or_else(|| "gemini-2.0-flash".to_owned());
    let is_vertex = body["api"] == "vertexai";
    let endpoint = media_endpoint(app, body, &model, "generateContent").await?;
    let mut text = Map::new();
    copy_as(&mut text, "text", body, "prompt");
    let mut media = Map::new();
    if let Some(mime) = mime {
        media.insert("mimeType".into(), json!(mime));
    }
    if let Some(data) = data {
        media.insert("data".into(), json!(data));
    }
    let request = json!({
        "contents": [{"role": "user", "parts": [text, {"inlineData": media}]}],
        "safetySettings": safety(is_vertex),
    });
    let reply = app
        .model_http
        .fetch(
            Method::POST,
            &endpoint.url,
            endpoint.headers,
            Some(json_bytes(&request)),
        )
        .await?;
    let status = reply.status();
    let mut data: Value = reply.json().await.map_err(parse_failure)?;
    if !status.is_success() {
        return Ok(json_error(StatusCode::INTERNAL_SERVER_ERROR));
    }
    if !storage::truthy(&data["candidates"]) {
        return Ok((
            StatusCode::INTERNAL_SERVER_ERROR,
            Html("No candidates found, image was most likely filtered."),
        )
            .into_response());
    }
    let first = data
        .pointer_mut("/candidates/0/content/parts/0")
        .filter(|part| !part.is_null())
        .ok_or_else(|| FetchError::unknown("Invalid Google caption candidate"))?;
    let text = first
        .get_mut("text")
        .filter(|text| storage::truthy(text))
        .map(Value::take);
    Ok(match text {
        Some(text) => Json(json!({"caption": text})).into_response(),
        None => (StatusCode::INTERNAL_SERVER_ERROR, Html("No caption found")).into_response(),
    })
}
