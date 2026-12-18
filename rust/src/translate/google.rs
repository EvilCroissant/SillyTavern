use std::sync::LazyLock;

use axum::{
    Json,
    body::Bytes,
    http::{HeaderValue, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use serde_json::{Value, json};
use url::form_urlencoded;

use crate::{
    AppState,
    accounts::Profile,
    files,
    model_compat::{encode_uri_component, headers, parse_failure, trimmed},
    model_http::FetchError,
    storage,
};

use super::{mapped_language, send_translation};

const LANGUAGES_JSON: &str = include_str!("../../vendor/google-translate-api-x/languages.json");
const BATCH_URL: &str = "https://translate.google.com/_/TranslateWebserverUi/data/batchexecute";
const BATCH_FORM: &str = "application/x-www-form-urlencoded;charset=UTF-8";
static LANGUAGES: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(LANGUAGES_JSON).expect("valid bundled Google languages"));

pub async fn list_voices() -> Json<&'static Value> {
    Json(&LANGUAGES)
}

fn language_code(language: &str) -> Option<&str> {
    if LANGUAGES.get(language).is_some() {
        return Some(language);
    }
    let lower = language.to_lowercase();
    LANGUAGES.as_object()?.iter().find_map(|(code, name)| {
        name.as_str()
            .filter(|name| name.to_lowercase() == lower)
            .map(|_| code.as_str())
    })
}

pub(super) async fn translate(app: &AppState, body: &Value) -> Result<Response, FetchError> {
    let text = trimmed(&body["text"]);
    let lang = trimmed(&mapped_language(&body["lang"], &[("pt-BR", "pt")]));
    if text.is_empty() || lang.is_empty() {
        return Ok(crate::model_compat::status(StatusCode::BAD_REQUEST));
    }
    let code = language_code(&lang)
        .ok_or_else(|| FetchError::unknown("Unsupported Google translation language"))?;
    let input = json!([[text, "auto", code, false], [null]]);
    let items = vec![json!(["MkEWBc", input.to_string(), null, "0"])];
    let reply = request(app, "MkEWBc", items, false).await?;
    let entries = envelopes(&reply)?;
    if entries.is_empty() {
        return Err(FetchError::unknown("Missing Google translation response"));
    }
    let mut text = None;
    for (_, value) in entries {
        let parts = value
            .pointer("/1/0/0")
            .filter(|parts| !parts.is_null())
            .ok_or_else(|| FetchError::unknown("Invalid Google translation response"))?;
        text = match parts.get(5).filter(|parts| !parts.is_null()) {
            Some(Value::Array(sentences)) => Some(json!(
                sentences
                    .iter()
                    .filter_map(|sentence| {
                        sentence
                            .get(0)
                            .filter(|part| storage::truthy(part))
                            .map(|part| storage::string_coercion(Some(part)))
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            )),
            Some(_) => return Err(FetchError::unknown("Invalid Google translation sentences")),
            None => parts.get(0).cloned(),
        };
    }
    let mut response = send_translation(text)?;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    Ok(response)
}

pub async fn generate_voice(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    voice(&app, &body).await.unwrap_or_else(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Html("Internal server error"),
        )
            .into_response()
    })
}

async fn voice(app: &AppState, body: &Value) -> Result<Response, FetchError> {
    let input = body
        .get("text")
        .filter(|input| !input.is_null())
        .ok_or_else(|| FetchError::unknown("Missing Google Translate speech input"))?;
    let default_voice = json!("en");
    let voice = body
        .get("voice")
        .filter(|voice| !voice.is_null())
        .unwrap_or(&default_voice);
    let payload = speech_items(input, voice)?;
    let reply = request(app, "jQ1olc", payload, true).await?;
    let entries = envelopes(&reply)?;
    if entries.iter().any(|(_, entry)| entry.is_null()) {
        return Err(FetchError::unknown("Missing Google Translate audio"));
    }
    let audio = match input {
        Value::Array(_) => {
            // The upstream tags replies with the original request position.
            let mut ordered = std::collections::BTreeMap::new();
            for (id, value) in entries {
                if let Some(id) = id {
                    ordered.insert(id, value);
                }
            }
            let mut bytes = Vec::new();
            for (index, (id, audio)) in ordered.into_iter().enumerate() {
                if index != id {
                    return Err(FetchError::unknown(
                        "Missing Google Translate audio segment",
                    ));
                }
                bytes.extend(audio_bytes(audio.get(0))?);
            }
            bytes
        }
        Value::Object(_) => {
            files::decode_base64("[object Object]").map_err(|error| FetchError::unknown(error.1))?
        }
        _ => audio_bytes(entries.last().and_then(|(_, entry)| entry.get(0)))?,
    };
    Ok(([(header::CONTENT_TYPE, "audio/mpeg")], audio).into_response())
}

fn speech_items(input: &Value, voice: &Value) -> Result<Vec<Value>, FetchError> {
    let sources: Vec<_> = match input {
        Value::Array(values) => values.iter().collect(),
        Value::Object(fields) => {
            let mut fields: Vec<_> = fields.iter().collect();
            fields.sort_by_cached_key(|(key, _)| {
                key.parse::<u32>()
                    .ok()
                    .filter(|index| index.to_string() == **key)
                    .unwrap_or(u32::MAX)
            });
            fields.into_iter().map(|(_, value)| value).collect()
        }
        input => vec![input],
    };
    sources
        .into_iter()
        .enumerate()
        .map(|(index, segment)| {
            if segment.is_null() {
                return Err(FetchError::unknown(
                    "Missing Google Translate audio segment",
                ));
            }
            let text = segment
                .get("text")
                .filter(|text| !text.is_null())
                .unwrap_or(segment);
            let length = match text {
                Value::String(text) => text.encode_utf16().count() as f64,
                Value::Array(values) => values.len() as f64,
                _ => storage::number_coercion(text.get("length")),
            };
            if length > 200.0 {
                return Err(FetchError::unknown(
                    "Google Translate audio segment exceeds 200 characters",
                ));
            }
            let to = segment
                .get("to")
                .filter(|to| !to.is_null())
                .unwrap_or(voice);
            let code = if storage::truthy(&segment["forceTo"]) {
                to.clone()
            } else {
                let code = to.as_str().and_then(language_code).ok_or_else(|| {
                    FetchError::unknown("Unsupported Google Translate speech language")
                })?;
                json!(code)
            };
            let args = json!([text, code, true]);
            Ok(json!(["jQ1olc", args.to_string(), null, radix36(index)]))
        })
        .collect()
}

fn audio_bytes(value: Option<&Value>) -> Result<Vec<u8>, FetchError> {
    let value = value
        .filter(|value| !value.is_null())
        .ok_or_else(|| FetchError::unknown("Missing Google Translate audio"))?;
    let text = storage::string_coercion(Some(value));
    files::decode_base64(&text).map_err(|error| FetchError::unknown(error.1))
}

fn radix36(mut index: usize) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut buffer = Vec::new();
    loop {
        buffer.push(char::from(DIGITS[index % 36]));
        index /= 36;
        if index == 0 {
            break;
        }
    }
    buffer.into_iter().rev().collect()
}

async fn request(
    app: &AppState,
    rpc: &str,
    items: Vec<Value>,
    native: bool,
) -> Result<String, FetchError> {
    let request_id = (1_000 + uuid::Uuid::new_v4().as_u128() % 9_000).to_string();
    let url = {
        let mut query = form_urlencoded::Serializer::new(String::new());
        query.extend_pairs([
            ("rpcids", rpc),
            ("source-path", "/"),
            ("f.sid", ""),
            ("bl", ""),
            ("hl", "en-US"),
            ("soc-app", "1"),
            ("soc-platform", "1"),
            ("soc-device", "1"),
            ("_reqid", &request_id),
            ("rt", "c"),
        ]);
        format!("{BATCH_URL}?{}", query.finish())
    };
    let form = Bytes::from(format!(
        "f.req={}&",
        encode_uri_component(&json!([items]).to_string())
    ));
    let mut headers = headers(BATCH_FORM);
    let reply = if native {
        headers.insert(header::ACCEPT_LANGUAGE, HeaderValue::from_static("*"));
        headers.insert("sec-fetch-mode", HeaderValue::from_static("cors"));
        app.model_http
            .fetch_native(Method::POST, &url, headers, form)
            .await?
    } else {
        app.model_http
            .fetch(Method::POST, &url, headers, Some(form))
            .await?
    };
    if !reply.status().is_success() {
        return Err(FetchError::unknown("Google Translate rejected the request"));
    }
    reply.text().await.map_err(parse_failure)
}

fn envelopes(reply: &str) -> Result<Vec<(Option<usize>, Value)>, FetchError> {
    let mut output = Vec::new();
    for line in reply.get(6..).unwrap_or_default().lines() {
        if !line.starts_with('[') || line.as_bytes().get(3) == Some(&b'e') {
            continue;
        }
        let messages: Vec<Value> =
            serde_json::from_str(line).map_err(|error| FetchError::unknown(error.to_string()))?;
        for message in messages {
            if message[0] != "wrb.fr" {
                continue;
            }
            let id = message
                .as_array()
                .and_then(|message| message.last())
                .and_then(|id| usize::from_str_radix(&storage::string_coercion(Some(id)), 36).ok());
            let encoded = message[2]
                .as_str()
                .ok_or_else(|| FetchError::unknown("Google Translate returned no result"))?;
            let data = serde_json::from_str(encoded)
                .map_err(|error| FetchError::unknown(error.to_string()))?;
            output.push((id, data));
        }
    }
    Ok(output)
}
