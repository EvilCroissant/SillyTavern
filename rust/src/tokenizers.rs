mod web;

use std::sync::OnceLock;

use axum::{
    Json, Router,
    extract::{Path, Query},
    http::{Method, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use sentencepiece_rs::SentencePieceProcessor;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tiktoken_rs::{CoreBPE, bpe_for_model};

use crate::{
    AppState,
    accounts::Profile,
    generation::TEXT_COMPLETION_MODELS,
    model_compat::{headers, json_bytes, json_error, provider_headers, status, trim_v1},
    storage,
};

const SENTENCEPIECE: [&str; 7] = [
    "llama",
    "nerdstash",
    "nerdstash_v2",
    "mistral",
    "yi",
    "gemma",
    "jamba",
];

#[derive(Default)]
pub struct Models {
    sentencepiece: [OnceLock<Option<SentencePieceProcessor>>; SENTENCEPIECE.len()],
    web: web::Models,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/tokenizers/{model}/encode", post(encode))
        .route("/api/tokenizers/{model}/encode/", post(encode))
        .route("/api/tokenizers/{model}/decode", post(decode))
        .route("/api/tokenizers/{model}/decode/", post(decode))
        .route("/api/tokenizers/openai/count", post(count))
        .route("/api/tokenizers/openai/count/", post(count))
        .route("/api/tokenizers/openai/count-batch", post(count_batch))
        .route("/api/tokenizers/openai/count-batch/", post(count_batch))
        .route("/api/tokenizers/remote/kobold/count", post(kobold_count))
        .route("/api/tokenizers/remote/kobold/count/", post(kobold_count))
        .route(
            "/api/tokenizers/remote/textgenerationwebui/encode",
            post(remote_encode),
        )
        .route(
            "/api/tokenizers/remote/textgenerationwebui/encode/",
            post(remote_encode),
        )
}

#[derive(Deserialize)]
pub(crate) struct ModelQuery {
    #[serde(default)]
    pub(crate) model: String,
}

enum Kind<'a> {
    Bpe(&'a str),
    SentencePiece(&'static str),
    Web(web::Model),
}

fn gpt_model(model: &str) -> &'static str {
    static GPT6: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"gpt-6(?:\.[0-9]+)?-").unwrap());
    if [
        "gpt-5",
        "o3",
        "o4-mini",
        "gpt-4o",
        "gpt-4.1",
        "gpt-4.5",
        "o1-preview",
        "o1-mini",
    ]
    .iter()
    .any(|pattern| model.contains(pattern))
        || model == "o1"
        || GPT6.is_match(model)
    {
        "gpt-4o"
    } else if model.contains("gpt-4-32k") {
        "gpt-4-32k"
    } else if model.contains("gpt-4") {
        "gpt-4"
    } else if model.contains("gpt-3.5-turbo-0301") {
        "gpt-3.5-turbo-0301"
    } else if model.contains("gpt-3.5-turbo") {
        "gpt-3.5-turbo"
    } else {
        ""
    }
}

fn message_kind(model: &str) -> Kind<'_> {
    let gpt = gpt_model(model);
    if !gpt.is_empty() {
        return Kind::Bpe(gpt);
    }
    if TEXT_COMPLETION_MODELS.contains(&model) {
        return Kind::Bpe(model);
    }
    choose_local(model, true).unwrap_or(Kind::Bpe("gpt-3.5-turbo"))
}

fn choose_local(model: &str, for_messages: bool) -> Option<Kind<'_>> {
    use Kind::{SentencePiece as Sp, Web};
    use web::Model::*;
    Some(if for_messages && model.contains("claude") {
        Web(Claude)
    } else if model.contains("llama3") || model.contains("llama-3") {
        Web(Llama3)
    } else if model.contains("llama") {
        Sp("llama")
    } else if model.contains("mistral") {
        Sp("mistral")
    } else if model.contains("yi") {
        Sp("yi")
    } else if !for_messages && model.contains("claude") {
        Web(Claude)
    } else if for_messages && model.contains("deepseek") {
        Web(Deepseek)
    } else if model.contains("gemma")
        || model.contains("gemini")
        || (for_messages && model.contains("learnlm"))
    {
        Sp("gemma")
    } else if model.contains("jamba") {
        Sp("jamba")
    } else if model.contains("qwen2") {
        Web(Qwen2)
    } else if model.contains("command-r") {
        Web(CommandR)
    } else if model.contains("command-a") {
        Web(CommandA)
    } else if model.contains("nemo") {
        Web(Nemo)
    } else if model.contains("deepseek") {
        Web(Deepseek)
    } else {
        return None;
    })
}

fn route_kind<'a>(route: &str, query: &'a str) -> Option<Kind<'a>> {
    let route = route.to_ascii_lowercase();
    match route.as_str() {
        "openai" => Some(choose_local(query, false).unwrap_or_else(|| message_kind(query))),
        "gpt2" => Some(Kind::Bpe("gpt2")),
        _ => SENTENCEPIECE
            .into_iter()
            .find(|name| *name == route)
            .map(Kind::SentencePiece)
            .or_else(|| web::Model::named(&route).map(Kind::Web)),
    }
}

enum Tokenizer<'a> {
    Bpe(&'static CoreBPE),
    SentencePiece(Option<&'a SentencePieceProcessor>),
    Web(Option<&'a hf_tokenizers::Tokenizer>),
}

impl<'a> Tokenizer<'a> {
    async fn load(app: &'a AppState, kind: Kind<'_>) -> Option<Self> {
        Some(match kind {
            Kind::Bpe(model) => {
                Self::Bpe(tokio::task::block_in_place(|| bpe_for_model(model)).ok()?)
            }
            Kind::SentencePiece(name) => {
                let index = SENTENCEPIECE.iter().position(|model| *model == name)?;
                let cell = &app.tokenizers.sentencepiece[index];
                let instance = tokio::task::block_in_place(|| {
                    cell.get_or_init(|| {
                        SentencePieceProcessor::open(
                            app.root
                                .join("src/tokenizers")
                                .join(format!("{name}.model")),
                        )
                        .inspect_err(|error| eprintln!("Failed to load {name} tokenizer: {error}"))
                        .ok()
                    })
                });
                Self::SentencePiece(instance.as_ref())
            }
            Kind::Web(model) => Self::Web(app.tokenizers.web.load(app, model).await),
        })
    }

    fn ids(&self, text: &str) -> Option<Vec<u32>> {
        match self {
            Self::Bpe(tokenizer) => {
                if text.contains("<|")
                    && tokenizer
                        .special_tokens()
                        .iter()
                        .any(|token| text.contains(token))
                {
                    return None;
                }
                tokenizer
                    .encode(text, &<_>::default())
                    .ok()
                    .map(|(ids, _)| ids)
            }
            Self::SentencePiece(Some(tokenizer)) => tokenizer
                .encode_to_ids(text)
                .ok()
                .map(|ids| ids.into_iter().map(|id| id as u32).collect()),
            Self::Web(Some(tokenizer)) => tokenizer
                .encode_fast(text, false)
                .ok()
                .map(|result| result.get_ids().to_vec()),
            _ => None,
        }
    }

    fn encoded(&self, text: &str) -> Option<Value> {
        if matches!(self, Self::SentencePiece(None)) {
            return Some(json!({"ids": [], "count": estimate(text)}));
        }
        let ids = self.ids(text)?;
        let chunks = match self {
            Self::SentencePiece(Some(tokenizer)) => tokenizer.encode(text).ok()?,
            Self::Bpe(tokenizer) => ids
                .iter()
                .map(|id| bpe_decode(tokenizer, std::slice::from_ref(id)))
                .collect::<Option<Vec<_>>>()?,
            Self::Web(Some(tokenizer)) => web_chunks(tokenizer, &ids)?,
            _ => return None,
        };
        Some(json!({"ids": ids, "count": ids.len(), "chunks": chunks}))
    }

    fn decoded(&self, ids: &[u32]) -> Option<Value> {
        Some(match self {
            Self::Bpe(tokenizer) => json!({"text": bpe_decode(tokenizer, ids)?}),
            Self::SentencePiece(Some(tokenizer)) => {
                let chunks = ids
                    .iter()
                    .map(|&id| tokenizer.decode_ids(&[id as usize]))
                    .collect::<Result<Vec<_>, _>>()
                    .ok()?;
                json!({"text": chunks.concat(), "chunks": chunks})
            }
            Self::Web(Some(tokenizer)) => json!({
                "text": tokenizer.decode(ids, false).ok()?,
                "chunks": web_chunks(tokenizer, ids)?,
            }),
            _ => return None,
        })
    }

    fn count(&self, messages: &[Value], legacy: bool) -> Option<usize> {
        if matches!(self, Self::Bpe(_)) {
            let mut count = if legacy { 12 } else { 3 };
            for message in messages {
                count += if legacy { 4 } else { 3 };
                visit_values(message, |key, value| {
                    let Some(ids) = value.as_str().and_then(|text| self.ids(text)) else {
                        return false;
                    };
                    count += ids.len();
                    if key == Some("name") {
                        count = if legacy { count - 1 } else { count + 1 };
                    }
                    true
                });
            }
            return Some(count);
        }
        if messages.iter().any(Value::is_null) {
            return None;
        }
        let mut text = String::new();
        let mut separator = "";
        for message in messages {
            visit_values(message, |_, value| {
                text.push_str(separator);
                if let Some(value) = value.as_str() {
                    text.push_str(value);
                } else if !value.is_null() {
                    text.push_str(&storage::string_coercion(Some(value)));
                }
                separator = "\n\n";
                true
            });
        }
        match self {
            Self::SentencePiece(None) => Some(estimate(&text)),
            _ => Some(self.ids(&text)?.len()),
        }
    }
}

fn visit_values(value: &Value, mut visit: impl FnMut(Option<&str>, &Value) -> bool) {
    match value {
        Value::Object(map) => map.iter().all(|(key, value)| visit(Some(key), value)),
        Value::Array(values) => values.iter().all(|value| visit(None, value)),
        Value::String(text) => text.encode_utf16().all(|unit| {
            let character = char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER);
            visit(None, &Value::String(character.to_string()))
        }),
        _ => true,
    };
}

fn bpe_decode(tokenizer: &CoreBPE, ids: &[u32]) -> Option<String> {
    let bytes = tokenizer.decode_bytes(ids).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    Some(text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned())
}

fn web_chunks(tokenizer: &hf_tokenizers::Tokenizer, ids: &[u32]) -> Option<Vec<String>> {
    let mut chunks = Vec::with_capacity(ids.len());
    let mut start = 0;
    for end in 1..=ids.len() {
        let text = tokenizer.decode(&ids[start..end], false).ok()?;
        if text != "�" {
            chunks.push(text);
            start = end;
        }
    }
    Some(chunks)
}

fn estimate(text: &str) -> usize {
    (text.len() as f64 / 3.35).ceil() as usize
}

fn uint32(value: &Value) -> u32 {
    let number = value.as_f64().or_else(|| match value {
        Value::Bool(value) => Some(u8::from(*value) as f64),
        Value::Number(_) => None,
        _ => storage::string_coercion(Some(value)).trim().parse().ok(),
    });
    number.unwrap_or(0.0).trunc().rem_euclid(4_294_967_296.0) as u32
}

async fn encode(
    Profile(app): Profile,
    Path(route): Path<String>,
    Query(query): Query<ModelQuery>,
    body: Option<Json<Value>>,
) -> Response {
    let Some(kind) = route_kind(&route, &query.model) else {
        return crate::api_not_found(axum::extract::State(app)).await;
    };
    let fallback = || json!({"ids": [], "count": 0, "chunks": []});
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let text = if !storage::truthy(&body["text"]) {
        ""
    } else if let Some(text) = body["text"].as_str() {
        text
    } else {
        return Json(fallback()).into_response();
    };
    let result = Tokenizer::load(&app, kind)
        .await
        .and_then(|model| tokio::task::block_in_place(|| model.encoded(text)));
    Json(result.unwrap_or_else(fallback)).into_response()
}

async fn decode(
    Profile(app): Profile,
    Path(route): Path<String>,
    Query(query): Query<ModelQuery>,
    body: Option<Json<Value>>,
) -> Response {
    let Some(kind) = route_kind(&route, &query.model) else {
        return crate::api_not_found(axum::extract::State(app)).await;
    };
    let fallback = if matches!(kind, Kind::Bpe(_)) {
        json!({"text": ""})
    } else {
        json!({"text": "", "chunks": []})
    };
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let ids = match &body["ids"] {
        Value::Array(ids) => ids.iter().map(uint32).collect::<Vec<_>>(),
        value if !storage::truthy(value) => Vec::new(),
        _ => return Json(fallback).into_response(),
    };
    let result = Tokenizer::load(&app, kind)
        .await
        .and_then(|model| tokio::task::block_in_place(|| model.decoded(&ids)));
    Json(result.unwrap_or(fallback)).into_response()
}

async fn count(
    Profile(app): Profile,
    Query(query): Query<ModelQuery>,
    body: Option<Json<Value>>,
) -> Json<Value> {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    let legacy = query.model.contains("gpt-3.5-turbo-0301");
    let result = if let Some(messages) = body.as_array() {
        Tokenizer::load(&app, message_kind(&query.model))
            .await
            .and_then(|model| tokio::task::block_in_place(|| model.count(messages, legacy)))
    } else {
        None
    };
    Json(json!({"token_count": result.unwrap_or_else(|| estimate(&body.to_string()))}))
}

async fn count_batch(
    Profile(app): Profile,
    Query(query): Query<ModelQuery>,
    body: Option<Json<Value>>,
) -> Response {
    let Some(Json(Value::Array(messages))) = body else {
        return status(StatusCode::BAD_REQUEST);
    };
    let legacy = query.model.contains("gpt-3.5-turbo-0301");
    let tokenizer = if messages.is_empty() {
        None
    } else {
        Tokenizer::load(&app, message_kind(&query.model)).await
    };
    let totals = tokio::task::block_in_place(|| {
        messages
            .iter()
            .map(|message| {
                tokenizer
                    .as_ref()
                    .and_then(|model| model.count(std::slice::from_ref(message), legacy))
                    .unwrap_or_else(|| estimate(&format!("[{message}]")))
            })
            .collect::<Vec<_>>()
    });
    Json(json!({"token_counts": totals})).into_response()
}

pub(crate) async fn bias_tokens(app: &AppState, model: &str, entries: &[Value]) -> Value {
    let kind = message_kind(model);
    if matches!(kind, Kind::Web(web::Model::Claude)) {
        return json!({});
    }
    let Some(tokenizer) = Tokenizer::load(app, kind).await else {
        return json!({});
    };
    if matches!(
        tokenizer,
        Tokenizer::SentencePiece(None) | Tokenizer::Web(None)
    ) {
        return json!({});
    }
    tokio::task::block_in_place(|| {
        let mut result = Map::new();
        for entry in entries {
            let Some(text) = entry["text"].as_str().filter(|text| !text.is_empty()) else {
                continue;
            };
            let explicit = serde_json::from_str::<Vec<f64>>(text).ok().map(|ids| {
                ids.into_iter()
                    .map(|id| id.trunc().rem_euclid(4_294_967_296.0) as u32)
                    .collect()
            });
            for id in explicit
                .or_else(|| tokenizer.ids(text))
                .into_iter()
                .flatten()
            {
                if let Some(value) = entry.get("value") {
                    result.insert(id.to_string(), value.clone());
                } else {
                    result.shift_remove(&id.to_string());
                }
            }
        }
        Value::Object(result)
    })
}

async fn kobold_count(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let base = storage::string_coercion(body.get("url"));
    let text = storage::string_coercion(body.get("text"));
    let url = format!(
        "{}/extra/tokencount",
        base.strip_suffix('/').unwrap_or(&base)
    );
    let request = json!({"prompt": text});
    let reply = request_tokens(&app, &url, headers("application/json"), &request).await;
    let Some(reply) = reply.filter(|reply| !reply.is_null()) else {
        return json_error(StatusCode::OK);
    };
    token_response(reply.get("value"), reply.get("ids"))
}

async fn remote_encode(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let api = body["api_type"].as_str().unwrap_or_default();
    let base = storage::string_coercion(body.get("url"));
    let text = storage::string_coercion(body.get("text"));
    let model = storage::string_coercion(body.get("model"));
    let (path, request) = match api {
        "tabby" => (
            "/v1/token/encode",
            json!({"text": text, "add_bos_token": false, "encode_special_tokens": false}),
        ),
        "koboldcpp" => (
            "/api/extra/tokencount",
            json!({"prompt": text, "special": false}),
        ),
        "llamacpp" => ("/tokenize", json!({"model": model, "content": text})),
        "vllm" => ("/tokenize", json!({"model": model, "prompt": text})),
        "aphrodite" => ("/v1/tokenize", json!({"model": model, "prompt": text})),
        "ooba" => ("/v1/internal/encode", json!({"text": text})),
        _ => return status(StatusCode::BAD_REQUEST),
    };
    let url = format!("{}{path}", trim_v1(&base));
    let Ok(headers) = provider_headers(
        &app,
        api,
        &base,
        body["secret_id"].as_str(),
        headers("application/json"),
    )
    .await
    else {
        return json_error(StatusCode::OK);
    };
    let Some(reply) = request_tokens(&app, &url, headers, &request).await else {
        return json_error(StatusCode::OK);
    };
    let length = reply["tokens"]
        .as_array()
        .map(|ids| json!(ids.len()))
        .or_else(|| {
            reply["tokens"]
                .as_str()
                .map(|text| json!(text.encode_utf16().count()))
        })
        .or_else(|| reply["tokens"].get("length").cloned());
    let count = ["length", "count", "value"]
        .into_iter()
        .find_map(|key| reply.get(key).filter(|value| !value.is_null()))
        .or(length.as_ref());
    let ids = reply
        .get("tokens")
        .filter(|value| !value.is_null())
        .or_else(|| reply.get("ids"));
    token_response(count, ids)
}

async fn request_tokens(
    app: &AppState,
    url: &str,
    headers: axum::http::HeaderMap,
    body: &Value,
) -> Option<Value> {
    let reply = app
        .model_http
        .fetch(Method::POST, url, headers, Some(json_bytes(body)))
        .await
        .ok()?;
    if reply.status().is_success() {
        reply.json().await.ok()
    } else {
        None
    }
}

fn token_response(count: Option<&Value>, ids: Option<&Value>) -> Response {
    let mut reply = Map::new();
    if let Some(count) = count {
        reply.insert("count".into(), count.clone());
    }
    reply.insert(
        "ids".into(),
        ids.filter(|value| !value.is_null())
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    Json(Value::Object(reply)).into_response()
}
