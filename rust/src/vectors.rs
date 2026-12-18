use std::{
    cmp::Ordering,
    path::{Path, PathBuf},
};

use axum::{
    Json, Router,
    extract::OriginalUri,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use reqwest::Url;
use serde_json::{Map, Value, json};

use crate::{
    App, AppState,
    accounts::Profile,
    catalog,
    model_compat::{apply_request_overrides, headers, json_bytes, parse_failure, status},
    model_http::FetchError,
    secrets, storage,
};

pub(crate) mod transformers;

const SOURCES: &[&str] = &[
    "transformers",
    "mistral",
    "openai",
    "extras",
    "palm",
    "togetherai",
    "nomicai",
    "cohere",
    "ollama",
    "llamacpp",
    "vllm",
    "webllm",
    "koboldcpp",
    "vertexai",
    "electronhub",
    "openrouter",
    "chutes",
    "nanogpt",
    "siliconflow",
    "workers_ai",
];

const OPENAI_SOURCES: &[(&str, &str, &str, &str)] = &[
    (
        "togetherai",
        "api_key_togetherai",
        "https://api.together.xyz/v1",
        "togethercomputer/m2-bert-80M-32k-retrieval",
    ),
    (
        "mistral",
        "api_key_mistralai",
        "https://api.mistral.ai/v1",
        "mistral-embed",
    ),
    (
        "openai",
        "api_key_openai",
        "https://api.openai.com/v1",
        "text-embedding-ada-002",
    ),
    (
        "electronhub",
        "api_key_electronhub",
        "https://api.electronhub.ai/v1",
        "text-embedding-3-small",
    ),
    (
        "openrouter",
        "api_key_openrouter",
        "https://openrouter.ai/api/v1",
        "openai/text-embedding-3-large",
    ),
    (
        "chutes",
        "api_key_chutes",
        "https://{{MODEL}}.chutes.ai/v1",
        "chutes-qwen-qwen3-embedding-8b",
    ),
    ("nanogpt", "api_key_nanogpt", "", "text-embedding-3-small"),
    (
        "siliconflow",
        "api_key_siliconflow",
        "https://api.siliconflow.com/v1",
        "Qwen/Qwen3-Embedding-0.6B",
    ),
    ("workers_ai", "api_key_workers_ai", "", "@cf/baai/bge-m3"),
];

#[derive(Clone)]
struct SourceSettings {
    model: String,
    extras_url: String,
    extras_key: String,
    api_url: String,
    keep: bool,
    embeddings: Value,
    url_override: Option<String>,
}

struct PendingItem {
    hash: Option<Value>,
    text: Option<Value>,
    index: Option<Value>,
}

#[derive(Clone)]
struct IndexItem {
    metadata: Value,
    score: f64,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/vector/query", post(query))
        .route("/api/vector/query-multi", post(query_multi))
        .route("/api/vector/insert", post(insert))
        .route("/api/vector/list", post(list))
        .route("/api/vector/delete", post(delete))
        .route("/api/vector/purge-all", post(purge_all))
        .route("/api/vector/purge", post(purge))
}

fn send_status(code: StatusCode) -> Response {
    status(code)
}

fn index_path(
    app: &App,
    collection_id: &str,
    source: &str,
    settings: &SourceSettings,
) -> Result<PathBuf, VectorFailure> {
    let source = storage::sanitize_filename(source);
    let collection_id = storage::sanitize_filename(collection_id);
    if source.is_empty() || collection_id.is_empty() {
        return Err(VectorFailure::Ordinary(
            "Vector source or collection ID is empty after sanitizing".into(),
        ));
    }
    Ok(app
        .user_data
        .profile
        .join("vectors")
        .join(source)
        .join(collection_id)
        .join(storage::sanitize_filename(&settings.model)))
}

fn empty_index() -> Value {
    json!({"version": 1, "metadata_config": {}, "items": []})
}

async fn read_index(folder: &Path) -> Result<Value, VectorFailure> {
    let path = folder.join("index.json");
    let bytes = tokio::fs::read(&path)
        .await
        .map_err(|error| VectorFailure::Ordinary(error.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|error| VectorFailure::Corrupt {
        folder: folder.to_path_buf(),
        message: error.to_string(),
    })
}

async fn ensure_index(folder: &Path) -> Result<Value, VectorFailure> {
    let path = folder.join("index.json");
    match tokio::fs::try_exists(&path).await {
        Ok(true) => read_index(folder).await,
        Ok(false) => {
            tokio::fs::create_dir_all(folder)
                .await
                .map_err(|error| VectorFailure::Ordinary(error.to_string()))?;
            write_index(folder, empty_index()).await?;
            Ok(empty_index())
        }
        Err(error) => Err(VectorFailure::Ordinary(error.to_string())),
    }
}

async fn write_index(folder: &Path, index: Value) -> Result<(), VectorFailure> {
    let path = folder.join("index.json");
    tokio::task::spawn_blocking(move || storage::write_json(&path, &index))
        .await
        .map_err(|error| VectorFailure::Ordinary(error.to_string()))?
        .map_err(|error| VectorFailure::Ordinary(error.to_string()))
}

enum VectorFailure {
    Corrupt { folder: PathBuf, message: String },
    Ordinary(String),
}

impl From<FetchError> for VectorFailure {
    fn from(error: FetchError) -> Self {
        Self::Ordinary(error.message)
    }
}

fn field(value: &Value, name: &str) -> String {
    storage::string_coercion(value.get(name))
}

fn source_settings(source: &str, body: &Value, app: &App) -> SourceSettings {
    let default_model = match source {
        "electronhub" => "text-embedding-3-small",
        "openrouter" => "openai/text-embedding-3-large",
        "mistral" => "mistral-embed",
        "nomicai" => "nomic-embed-text-v1.5",
        "chutes" => "chutes-qwen-qwen3-embedding-8b",
        "nanogpt" => "text-embedding-3-small",
        "siliconflow" => "Qwen/Qwen3-Embedding-0.6B",
        "workers_ai" => "@cf/baai/bge-m3",
        "palm" | "vertexai" => "text-embedding-005",
        _ => "",
    };
    let model = if source == "transformers" {
        catalog::config_text(&app.config, "extensions.models.embedding").unwrap_or_default()
    } else if source == "mistral" || source == "nomicai" {
        default_model.to_owned()
    } else if source == "openrouter" {
        let requested = field(body, "model");
        if requested.is_empty() {
            default_model.to_owned()
        } else {
            requested
        }
    } else if matches!(
        source,
        "electronhub" | "chutes" | "nanogpt" | "siliconflow" | "workers_ai" | "palm" | "vertexai"
    ) {
        if storage::truthy(&body["model"]) {
            field(body, "model")
        } else {
            default_model.to_owned()
        }
    } else if source == "llamacpp" {
        body.get("model")
            .filter(|value| storage::truthy(value))
            .map(|value| storage::string_coercion(Some(value)))
            .unwrap_or_default()
    } else if matches!(
        source,
        "togetherai" | "openai" | "cohere" | "vllm" | "ollama" | "webllm" | "koboldcpp"
    ) {
        field(body, "model")
    } else {
        String::new()
    };
    let url_override = match source {
        "siliconflow" if body["siliconflow_endpoint"] == "cn" => {
            Some("https://api.siliconflow.cn/v1".to_owned())
        }
        "workers_ai" => {
            let account = body
                .get("workers_ai_account_id")
                .filter(|value| storage::truthy(value))
                .map(|value| storage::string_coercion(Some(value)))
                .unwrap_or_default();
            let account = account.trim();
            if account.is_empty() {
                None
            } else {
                Some(format!(
                    "https://api.cloudflare.com/client/v4/accounts/{}/ai/v1",
                    crate::model_compat::encode_uri_component(account)
                ))
            }
        }
        _ => None,
    };
    SourceSettings {
        model,
        extras_url: field(body, "extrasUrl"),
        extras_key: field(body, "extrasKey"),
        api_url: field(body, "apiUrl"),
        keep: storage::truthy(&body["keep"]),
        embeddings: body
            .get("embeddings")
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or_else(|| json!({})),
        url_override,
    }
}

async fn secret(app: &AppState, key: &'static str) -> Result<String, FetchError> {
    let app = app.clone();
    storage::blocking(move || secrets::active_secret(&app, key, None))
        .await
        .map(|value| value.unwrap_or_default())
        .map_err(|error| FetchError::unknown(error.1))
}

fn bearer(headers: &mut HeaderMap, key: &str) -> Result<(), FetchError> {
    if !key.is_empty() {
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|_| FetchError::unknown("Invalid authorization value"))?,
        );
    }
    Ok(())
}

async fn send_embedding_request(
    app: &AppState,
    url: &str,
    headers: HeaderMap,
    payload: Value,
) -> Result<Value, FetchError> {
    let response = app
        .model_http
        .fetch(Method::POST, url, headers, Some(json_bytes(&payload)))
        .await?;
    if !response.status().is_success() {
        return Err(FetchError::unknown(
            "Embedding provider rejected the request",
        ));
    }
    response.json().await.map_err(parse_failure)
}

fn local_headers(app: &App, url: &str, key: &str) -> Result<HeaderMap, FetchError> {
    let mut headers = headers("application/json");
    bearer(&mut headers, key)?;
    apply_request_overrides(app, url, &mut headers)?;
    crate::model_compat::client_name_headers(&mut headers);
    Ok(headers)
}

async fn openai_batch(
    app: &AppState,
    source: &str,
    settings: &SourceSettings,
    texts: &[Value],
) -> Result<Vec<Value>, FetchError> {
    let (_, key_name, base, default_model) = OPENAI_SOURCES
        .iter()
        .find(|entry| entry.0 == source)
        .ok_or_else(|| FetchError::unknown("Unknown source"))?;
    let api_key = secret(app, key_name).await?;
    if api_key.is_empty() {
        return Err(FetchError::unknown("No API key found"));
    }
    let model = if settings.model.is_empty() {
        (*default_model).to_owned()
    } else {
        settings.model.clone()
    };
    let base = settings.url_override.as_deref().unwrap_or(base);
    let base = if source == "chutes" && settings.url_override.is_none() {
        if !crate::model_compat::valid_host_label(&model) {
            return Err(FetchError::unknown(
                "Model name is not valid for source chutes",
            ));
        }
        base.replace("{{MODEL}}", &model)
    } else if source == "nanogpt" && settings.url_override.is_none() {
        format!("{}/v1", crate::model_compat::nanogpt_api(app))
    } else {
        base.to_owned()
    };
    if source == "workers_ai" && settings.url_override.is_none() {
        return Err(FetchError::unknown(
            "No API URL configured for source workers_ai",
        ));
    }
    let url = format!("{}/embeddings", base.trim_end_matches('/'));
    let mut request_headers = headers("application/json");
    bearer(&mut request_headers, &api_key)?;
    if source == "openrouter" {
        request_headers.insert(
            "http-referer",
            HeaderValue::from_static("https://sillytavern.app"),
        );
        request_headers.insert("x-title", HeaderValue::from_static("SillyTavern"));
    }
    let mut payload = json!({"input": texts, "model": model});
    if source == "chutes" {
        payload["model"] = Value::Null;
    }
    let mut response = send_embedding_request(app, &url, request_headers, payload).await?;
    let rows = response["data"]
        .as_array_mut()
        .ok_or_else(|| FetchError::unknown("API response was not an array"))?;
    rows.sort_by(|left, right| {
        let left = storage::number_coercion(left.get("index"));
        let right = storage::number_coercion(right.get("index"));
        left.partial_cmp(&right).unwrap_or(Ordering::Equal)
    });
    Ok(rows.iter().map(|row| row["embedding"].clone()).collect())
}

async fn vectors_for_batch(
    app: &AppState,
    source: &str,
    settings: &SourceSettings,
    texts: &[Value],
    is_query: bool,
    body: &Value,
) -> Result<Vec<Value>, FetchError> {
    if OPENAI_SOURCES.iter().any(|entry| entry.0 == source) {
        return openai_batch(app, source, settings, texts).await;
    }
    match source {
        "nomicai" => {
            let key = secret(app, "api_key_nomicai").await?;
            if key.is_empty() {
                return Err(FetchError::unknown("No API key found"));
            }
            let url = "https://api-atlas.nomic.ai/v1/embedding/text";
            let mut request_headers = headers("application/json");
            bearer(&mut request_headers, &key)?;
            let data = send_embedding_request(
                app,
                url,
                request_headers,
                json!({
                    "texts": texts,
                    "model": "nomic-embed-text-v1.5"
                }),
            )
            .await?;
            data["embeddings"]
                .as_array()
                .cloned()
                .ok_or_else(|| FetchError::unknown("API response was not an array"))
        }
        "cohere" => {
            let key = secret(app, "api_key_cohere").await?;
            if key.is_empty() {
                return Err(FetchError::unknown("No API key found"));
            }
            let url = "https://api.cohere.ai/v2/embed";
            let mut request_headers = headers("application/json");
            bearer(&mut request_headers, &key)?;
            let data = send_embedding_request(
                app,
                url,
                request_headers,
                json!({
                    "texts": texts,
                    "model": settings.model,
                    "embedding_types": ["float"],
                    "input_type": if is_query { "search_query" } else { "search_document" },
                    "truncate": "END"
                }),
            )
            .await?;
            data["embeddings"]["float"]
                .as_array()
                .cloned()
                .ok_or_else(|| FetchError::unknown("API response was not an array"))
        }
        "extras" => {
            let mut url =
                Url::parse(&settings.extras_url).map_err(|_| FetchError::unknown("Invalid URL"))?;
            url.set_path("/api/embeddings/compute");
            let url = url.to_string();
            let mut request_headers = headers("application/json");
            bearer(&mut request_headers, &settings.extras_key)?;
            let input = if texts.len() == 1 && is_query {
                texts[0].clone()
            } else {
                Value::Array(texts.to_vec())
            };
            let data =
                send_embedding_request(app, &url, request_headers, json!({"text": input})).await?;
            match &data["embedding"] {
                Value::Array(items) if items.first().is_some_and(Value::is_array) => {
                    Ok(items.clone())
                }
                vector if texts.len() == 1 => Ok(vec![vector.clone()]),
                _ => Err(FetchError::unknown("Extras response was not an array")),
            }
        }
        "ollama" => {
            let mut url =
                Url::parse(&settings.api_url).map_err(|_| FetchError::unknown("Invalid URL"))?;
            url.set_path("/api/embed");
            let url = url.to_string();
            let request_headers = local_headers(app, &url, "")?;
            let mut payload = json!({"input": texts, "model": settings.model, "truncate": true});
            if settings.keep {
                payload["keep_alive"] = json!(-1);
            }
            let data = send_embedding_request(app, &url, request_headers, payload).await?;
            data["embeddings"]
                .as_array()
                .cloned()
                .ok_or_else(|| FetchError::unknown("API response was not an array"))
        }
        "llamacpp" | "vllm" => {
            let base = crate::model_compat::trim_v1(&settings.api_url);
            let url = format!("{}/v1/embeddings", base.trim_end_matches('/'));
            let key_name = if source == "llamacpp" {
                "api_key_llamacpp"
            } else {
                "api_key_vllm"
            };
            let key = secret(app, key_name).await?;
            let request_headers = local_headers(app, &url, &key)?;
            let payload = if source == "llamacpp" && settings.model.is_empty() {
                json!({"input": texts})
            } else {
                json!({"input": texts, "model": settings.model})
            };
            let mut data = send_embedding_request(app, &url, request_headers, payload).await?;
            let rows = data["data"]
                .as_array_mut()
                .ok_or_else(|| FetchError::unknown("API response was not an array"))?;
            rows.sort_by(|left, right| {
                storage::number_coercion(left.get("index"))
                    .partial_cmp(&storage::number_coercion(right.get("index")))
                    .unwrap_or(Ordering::Equal)
            });
            Ok(rows.iter().map(|row| row["embedding"].clone()).collect())
        }
        "palm" | "vertexai" => {
            google_batch(app, body, &settings.model, texts, source == "vertexai").await
        }
        "webllm" | "koboldcpp" => Ok(texts
            .iter()
            .map(|text| {
                settings
                    .embeddings
                    .get(storage::string_coercion(Some(text)))
                    .cloned()
                    .unwrap_or(Value::Null)
            })
            .collect()),
        "transformers" => {
            let texts = texts
                .iter()
                .map(|text| storage::string_coercion(Some(text)))
                .collect::<Vec<_>>();
            transformers::embeddings(app, &settings.model, &texts)
                .await
                .map(|vectors| vectors.into_iter().map(Value::Array).collect())
                .map_err(FetchError::unknown)
        }
        _ => Err(FetchError::unknown(format!(
            "Unknown vector source {source}"
        ))),
    }
}

async fn google_batch(
    app: &AppState,
    body: &Value,
    model: &str,
    texts: &[Value],
    vertex: bool,
) -> Result<Vec<Value>, FetchError> {
    let endpoint = if vertex {
        "predict"
    } else {
        "batchEmbedContents"
    };
    let (url, request_headers) =
        crate::chat_completion::gemini::vector_endpoint(app, body, model, endpoint).await?;
    let payload = if vertex {
        json!({"instances": texts.iter().map(|text| json!({"content": text})).collect::<Vec<_>>()})
    } else {
        json!({"requests": texts.iter().map(|text| json!({"model": format!("models/{model}"), "content": {"parts": [{"text": text}]}})).collect::<Vec<_>>()})
    };
    let data = send_embedding_request(app, &url, request_headers, payload).await?;
    let key = if vertex { "predictions" } else { "embeddings" };
    let rows = data[key]
        .as_array()
        .ok_or_else(|| FetchError::unknown("Google did not return an array"))?;
    Ok(rows
        .iter()
        .map(|row| {
            if vertex {
                row["embeddings"]["values"].clone()
            } else {
                row["values"].clone()
            }
        })
        .collect())
}

async fn batches(
    app: &AppState,
    source: &str,
    settings: &SourceSettings,
    texts: &[Value],
    query: bool,
    body: &Value,
) -> Result<Vec<Value>, FetchError> {
    if !texts.is_empty() && matches!(source, "webllm" | "koboldcpp") {
        return vectors_for_batch(app, source, settings, texts, query, body).await;
    }
    let mut result = Vec::new();
    for batch in texts.chunks(10) {
        result.extend(vectors_for_batch(app, source, settings, batch, query, body).await?);
    }
    Ok(result)
}

fn vector_for_query(vector: &Value) -> f64 {
    let Some(vector) = vector.as_array() else {
        return f64::NAN;
    };
    vector
        .iter()
        .fold(0.0, |sum, value| {
            let value = storage::number_coercion(Some(value));
            sum + value * value
        })
        .sqrt()
}

fn dot_product(left: &Value, right: &Value) -> f64 {
    let Some(left) = left.as_array() else {
        return f64::NAN;
    };
    let Some(right) = right.as_array() else {
        return f64::NAN;
    };
    left.iter().enumerate().fold(0.0, |sum, (index, value)| {
        let value = storage::number_coercion(Some(value));
        let other = storage::number_coercion(right.get(index));
        sum + value * other
    })
}

fn js_score(query: &Value, query_norm: f64, item: &Value) -> f64 {
    let norm = storage::number_coercion(item.get("norm"));
    dot_product(query, &item["vector"]) / (query_norm * norm)
}

fn js_top_k(value: Option<&Value>) -> f64 {
    let value = storage::number_coercion(value);
    if value == 0.0 || value.is_nan() {
        10.0
    } else {
        value
    }
}

fn js_threshold(value: Option<&Value>) -> f64 {
    let threshold = storage::number_coercion(value);
    if threshold == 0.0 || threshold.is_nan() {
        0.0
    } else {
        threshold
    }
}

fn slice_len(length: usize, top_k: f64) -> usize {
    if top_k.is_nan() || top_k == 0.0 {
        return 0;
    }
    if top_k.is_sign_positive() {
        if top_k.is_infinite() {
            length
        } else {
            (top_k.trunc() as usize).min(length)
        }
    } else if top_k.is_infinite() {
        0
    } else {
        (length as f64 + top_k.trunc()).max(0.0) as usize
    }
}

fn compare_scores(left: f64, right: f64) -> Ordering {
    right.partial_cmp(&left).unwrap_or(Ordering::Equal)
}

fn number_json(value: f64) -> Value {
    serde_json::Number::from_f64(value)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

async fn query_items(
    folder: &Path,
    index: &Value,
    query: &Value,
    top_k: f64,
) -> Result<Vec<IndexItem>, VectorFailure> {
    if query.is_null() {
        return Err(VectorFailure::Ordinary(
            "Missing query embedding".to_owned(),
        ));
    }
    let query_norm = vector_for_query(query);
    let items = index["items"]
        .as_array()
        .ok_or_else(|| VectorFailure::Ordinary("Invalid index items".into()))?;
    let mut scores: Vec<_> = items
        .iter()
        .enumerate()
        .map(|(position, item)| (position, js_score(query, query_norm, item)))
        .collect();
    scores.sort_by(|left, right| compare_scores(left.1, right.1));
    scores.truncate(slice_len(scores.len(), top_k));
    let mut results = Vec::with_capacity(scores.len());
    for (position, score) in scores {
        let item = &items[position];
        let metadata = if let Some(name) = item["metadataFile"]
            .as_str()
            .filter(|name| !name.is_empty())
        {
            let path = storage::safe_path(folder, &[name])
                .map_err(|error| VectorFailure::Ordinary(error.to_string()))?;
            let bytes = tokio::fs::read(path)
                .await
                .map_err(|error| VectorFailure::Ordinary(error.to_string()))?;
            serde_json::from_slice(&bytes)
                .map_err(|error| VectorFailure::Ordinary(error.to_string()))?
        } else {
            item["metadata"].clone()
        };
        results.push(IndexItem { metadata, score });
    }
    Ok(results)
}

fn js_number(value: Option<&Value>) -> Value {
    number_json(storage::number_coercion(value))
}

fn metadata_filter_hash_in(metadata: &Value, hashes: &[Value]) -> bool {
    let Some(value) = metadata.get("hash") else {
        return false;
    };
    if value.is_boolean() || value.is_null() {
        return false;
    }
    hashes
        .iter()
        .any(|hash| match (value.as_number(), hash.as_number()) {
            (Some(left), Some(right)) => left.as_f64() == right.as_f64(),
            _ => value == hash,
        })
}

fn js_truthy(value: &Value) -> bool {
    storage::truthy(value)
}

fn prepare_item(index: &Value, vector: Value, metadata: Value) -> (Value, Option<(String, Value)>) {
    let norm = number_json(vector_for_query(&vector));
    let mut stored_metadata = metadata.clone();
    let mut sidecar = None;
    if let Some(indexed) = index["metadata_config"]["indexed"]
        .as_array()
        .filter(|values| !values.is_empty())
    {
        let mut selected = Map::new();
        for key in indexed.iter().filter_map(Value::as_str) {
            if js_truthy(&metadata[key]) {
                selected.insert(key.to_owned(), metadata[key].clone());
            }
        }
        stored_metadata = Value::Object(selected);
        let filename = format!("{}.json", uuid::Uuid::new_v4());
        sidecar = Some((filename, metadata));
    }
    let item = json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "metadata": stored_metadata,
        "vector": vector,
        "norm": norm,
    });
    (item, sidecar)
}

async fn query(
    Profile(app): Profile,
    OriginalUri(uri): OriginalUri,
    body: Option<Json<Value>>,
) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    if !js_truthy(&body["collectionId"]) || !js_truthy(&body["searchText"]) {
        return send_status(StatusCode::BAD_REQUEST);
    }
    let collection = field(&body, "collectionId");
    let search = field(&body, "searchText");
    let source = field(&body, "source");
    let source = if source.is_empty() {
        "transformers"
    } else {
        &source
    };
    let settings = source_settings(source, &body, &app);
    let Ok(folder) = index_path(&app, &collection, source, &settings) else {
        return send_status(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let result = async {
        let index = {
            let _guard = app.user_data.writes.lock().await;
            ensure_index(&folder).await?
        };
        let vector = batches(
            &app,
            source,
            &settings,
            &[Value::String(search)],
            true,
            &body,
        )
        .await?
        .into_iter()
        .next()
        .unwrap_or(Value::Null);
        let top_k = js_top_k(body.get("topK"));
        let threshold = js_threshold(body.get("threshold"));
        let rows = query_items(&folder, &index, &vector, top_k).await?;
        let metadata = rows
            .iter()
            .filter(|row| row.score >= threshold)
            .map(|row| row.metadata.clone())
            .collect::<Vec<_>>();
        let hashes = rows
            .iter()
            .map(|row| js_number(row.metadata.get("hash")))
            .collect::<Vec<_>>();
        Ok::<_, VectorFailure>(
            Json(json!({"metadata": metadata, "hashes": hashes})).into_response(),
        )
    }
    .await;
    finish_result(result, &app, &uri).await
}

async fn query_multi(
    Profile(app): Profile,
    OriginalUri(uri): OriginalUri,
    body: Option<Json<Value>>,
) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    if !body["collectionIds"].is_array() || !js_truthy(&body["searchText"]) {
        return send_status(StatusCode::BAD_REQUEST);
    }
    let collections = body["collectionIds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| storage::string_coercion(Some(value)))
        .collect::<Vec<_>>();
    let search = field(&body, "searchText");
    let source = field(&body, "source");
    let source = if source.is_empty() {
        "transformers"
    } else {
        &source
    };
    let settings = source_settings(source, &body, &app);
    let result = async {
        let vector = batches(
            &app,
            source,
            &settings,
            &[Value::String(search)],
            true,
            &body,
        )
        .await?
        .into_iter()
        .next()
        .unwrap_or(Value::Null);
        let top_k = js_top_k(body.get("topK"));
        let threshold = js_threshold(body.get("threshold"));
        let mut rows = Vec::new();
        let _guard = app.user_data.writes.lock().await;
        for collection in &collections {
            let folder = index_path(&app, collection, source, &settings)?;
            let index = ensure_index(&folder).await?;
            rows.extend(
                query_items(&folder, &index, &vector, top_k)
                    .await?
                    .into_iter()
                    .map(|row| (collection.clone(), row)),
            );
        }
        rows.sort_by(|left, right| compare_scores(left.1.score, right.1.score));
        rows.retain(|row| row.1.score >= threshold);
        rows.truncate(slice_len(rows.len(), top_k));
        let mut grouped = Map::new();
        for (collection, row) in rows {
            let result = grouped
                .entry(collection)
                .or_insert_with(|| json!({"hashes": [], "metadata": []}));
            result["hashes"]
                .as_array_mut()
                .unwrap()
                .push(js_number(row.metadata.get("hash")));
            result["metadata"]
                .as_array_mut()
                .unwrap()
                .push(row.metadata.clone());
        }
        Ok::<_, VectorFailure>(Json(Value::Object(grouped)).into_response())
    }
    .await;
    finish_result(result, &app, &uri).await
}

async fn insert(
    Profile(app): Profile,
    OriginalUri(uri): OriginalUri,
    body: Option<Json<Value>>,
) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    if !body["items"].is_array() || !js_truthy(&body["collectionId"]) {
        return send_status(StatusCode::BAD_REQUEST);
    }
    let incoming = body["items"].as_array().unwrap();
    let Some(items) = incoming
        .iter()
        .map(|item| {
            (!item.is_null()).then(|| PendingItem {
                hash: item.get("hash").cloned(),
                text: item.get("text").cloned(),
                index: item.get("index").cloned(),
            })
        })
        .collect::<Option<Vec<_>>>()
    else {
        return send_status(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let collection = field(&body, "collectionId");
    let source = field(&body, "source");
    let source = if source.is_empty() {
        "transformers"
    } else {
        &source
    };
    let settings = source_settings(source, &body, &app);
    let Ok(folder) = index_path(&app, &collection, source, &settings) else {
        return send_status(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let texts = items
        .iter()
        .map(|item| {
            item.text.clone().unwrap_or_else(|| {
                if matches!(source, "webllm" | "koboldcpp") {
                    Value::String("undefined".to_owned())
                } else {
                    Value::Null
                }
            })
        })
        .collect::<Vec<_>>();
    let result = async {
        {
            let _guard = app.user_data.writes.lock().await;
            ensure_index(&folder).await?;
        }
        let mut vectors = batches(&app, source, &settings, &texts, false, &body).await?;
        vectors.truncate(items.len());
        if vectors.len() != items.len() || vectors.iter().any(|vector| !storage::truthy(vector)) {
            return Err(VectorFailure::Ordinary("Vector is required".into()));
        }
        let _guard = app.user_data.writes.lock().await;
        let mut index = ensure_index(&folder).await?;
        for (item, vector) in items.into_iter().zip(vectors) {
            let mut metadata = Map::new();
            for (key, value) in [
                ("hash", item.hash),
                ("text", item.text),
                ("index", item.index),
            ] {
                if let Some(value) = value {
                    metadata.insert(key.to_owned(), value);
                }
            }
            let (mut row, sidecar) = prepare_item(&index, vector, Value::Object(metadata));
            if let Some((filename, data)) = sidecar {
                let bytes = serde_json::to_vec(&data)
                    .map_err(|error| VectorFailure::Ordinary(error.to_string()))?;
                tokio::fs::write(folder.join(&filename), bytes)
                    .await
                    .map_err(|error| VectorFailure::Ordinary(error.to_string()))?;
                row["metadataFile"] = json!(filename);
            }
            index["items"]
                .as_array_mut()
                .ok_or_else(|| VectorFailure::Ordinary("Invalid index items".into()))?
                .push(row);
        }
        write_index(&folder, index).await?;
        Ok::<_, VectorFailure>(send_status(StatusCode::OK))
    }
    .await;
    finish_result(result, &app, &uri).await
}

async fn list(
    Profile(app): Profile,
    OriginalUri(uri): OriginalUri,
    body: Option<Json<Value>>,
) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    if !js_truthy(&body["collectionId"]) {
        return send_status(StatusCode::BAD_REQUEST);
    }
    let collection = field(&body, "collectionId");
    let source = field(&body, "source");
    let source = if source.is_empty() {
        "transformers"
    } else {
        &source
    };
    let settings = source_settings(source, &body, &app);
    let Ok(folder) = index_path(&app, &collection, source, &settings) else {
        return send_status(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let result = async {
        let _guard = app.user_data.writes.lock().await;
        let index = ensure_index(&folder).await?;
        let rows = index["items"]
            .as_array()
            .ok_or_else(|| VectorFailure::Ordinary("Invalid index items".into()))?;
        Ok::<_, VectorFailure>(
            Json(Value::Array(
                rows.iter()
                    .map(|row| js_number(row["metadata"].get("hash")))
                    .collect(),
            ))
            .into_response(),
        )
    }
    .await;
    finish_result(result, &app, &uri).await
}

async fn delete(
    Profile(app): Profile,
    OriginalUri(uri): OriginalUri,
    body: Option<Json<Value>>,
) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    if !body["hashes"].is_array() || !js_truthy(&body["collectionId"]) {
        return send_status(StatusCode::BAD_REQUEST);
    }
    let collection = field(&body, "collectionId");
    let source = field(&body, "source");
    let source = if source.is_empty() {
        "transformers"
    } else {
        &source
    };
    let settings = source_settings(source, &body, &app);
    let Ok(folder) = index_path(&app, &collection, source, &settings) else {
        return send_status(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let hashes = body["hashes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hash| js_number(Some(hash)))
        .collect::<Vec<_>>();
    let result = async {
        let _guard = app.user_data.writes.lock().await;
        let mut index = ensure_index(&folder).await?;
        let rows = index["items"]
            .as_array_mut()
            .ok_or_else(|| VectorFailure::Ordinary("Invalid index items".into()))?;
        rows.retain(|row| !metadata_filter_hash_in(&row["metadata"], &hashes));
        write_index(&folder, index).await?;
        Ok::<_, VectorFailure>(send_status(StatusCode::OK))
    }
    .await;
    finish_result(result, &app, &uri).await
}

async fn purge_all(Profile(app): Profile) -> Response {
    let _guard = app.user_data.writes.lock().await;
    for source in SOURCES {
        let path = app
            .user_data
            .profile
            .join("vectors")
            .join(storage::sanitize_filename(source));
        match tokio::fs::try_exists(&path).await {
            Ok(true) => {
                if let Err(error) = remove_path(&path).await {
                    eprintln!("{error}");
                    return send_status(StatusCode::INTERNAL_SERVER_ERROR);
                }
            }
            Ok(false) => {}
            Err(error) => {
                eprintln!("{error}");
                return send_status(StatusCode::INTERNAL_SERVER_ERROR);
            }
        }
    }
    send_status(StatusCode::OK)
}

async fn purge(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    let collection = storage::sanitize_filename(&field(&body, "collectionId"));
    if collection.is_empty() {
        return send_status(StatusCode::BAD_REQUEST);
    }
    let _guard = app.user_data.writes.lock().await;
    for source in SOURCES {
        let path = app
            .user_data
            .profile
            .join("vectors")
            .join(storage::sanitize_filename(source))
            .join(&collection);
        match tokio::fs::try_exists(&path).await {
            Ok(true) => {
                if let Err(error) = remove_path(&path).await {
                    eprintln!("{error}");
                    return send_status(StatusCode::INTERNAL_SERVER_ERROR);
                }
            }
            Ok(false) => {}
            Err(error) => {
                eprintln!("{error}");
                return send_status(StatusCode::INTERNAL_SERVER_ERROR);
            }
        }
    }
    send_status(StatusCode::OK)
}

async fn remove_path(path: &Path) -> std::io::Result<()> {
    let metadata = match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() || metadata.is_file() {
        tokio::fs::remove_file(path).await
    } else {
        tokio::fs::remove_dir_all(path).await
    }
}

async fn finish_result(
    result: Result<Response, VectorFailure>,
    app: &AppState,
    uri: &axum::http::Uri,
) -> Response {
    match result {
        Ok(response) => response,
        Err(VectorFailure::Corrupt { folder, message })
            if !uri.query().unwrap_or_default().contains("regenerated=true") =>
        {
            let query = uri.to_string();
            let _guard = app.user_data.writes.lock().await;
            if let Err(error) = tokio::fs::remove_dir_all(&folder).await
                && error.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("{error}");
                return send_status(StatusCode::INTERNAL_SERVER_ERROR);
            }
            eprintln!(
                "Corrupted vector index detected at {}: {message}",
                folder.display()
            );
            let location = format!("{query}?regenerated=true");
            (
                StatusCode::TEMPORARY_REDIRECT,
                [(header::LOCATION, location.clone())],
                format!(
                    "Temporary Redirect. Redirecting to {}",
                    html_escape(&location)
                ),
            )
                .into_response()
        }
        Err(error) => {
            let message = match error {
                VectorFailure::Corrupt { message, .. } | VectorFailure::Ordinary(message) => {
                    message
                }
            };
            eprintln!("{message}");
            send_status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitization_matches_common_vectra_directory_names() {
        assert_eq!(storage::sanitize_filename("a/b\\c"), "abc");
        assert_eq!(storage::sanitize_filename("name. "), "name");
        assert_eq!(storage::sanitize_filename("COM1.txt"), "");
    }

    #[test]
    fn negative_top_k_uses_array_slice_semantics() {
        assert_eq!(slice_len(8, -2.0), 6);
        assert_eq!(slice_len(8, 20.0), 8);
    }
}
