mod bing;
mod google;

use axum::{
    Json, Router,
    body::Bytes,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use url::{Url, form_urlencoded};

use crate::{
    AppState,
    accounts::Profile,
    catalog,
    model_compat::{
        encode_uri_component, headers, json_bytes, parse_failure, send_json_value, status,
    },
    model_http::FetchError,
    secrets, storage,
};

pub use bing::Bing;
pub use google::{generate_voice, list_voices};

const FORM: &str = "application/x-www-form-urlencoded";

#[derive(Clone, Copy)]
enum Provider {
    Libre,
    Google,
    Yandex,
    Lingva,
    DeepL,
    OneRing,
    DeepLx,
    Bing,
}

pub fn routes() -> Router<AppState> {
    let providers = [
        ("libre", Provider::Libre),
        ("google", Provider::Google),
        ("yandex", Provider::Yandex),
        ("lingva", Provider::Lingva),
        ("deepl", Provider::DeepL),
        ("onering", Provider::OneRing),
        ("deeplx", Provider::DeepLx),
        ("bing", Provider::Bing),
    ];
    providers
        .into_iter()
        .fold(Router::new(), |router, (name, provider)| {
            router.route(
                &format!("/api/translate/{name}"),
                post(move |profile: Profile, body: Option<Json<Value>>| {
                    translate(profile, body, provider)
                }),
            )
        })
}

async fn translate(
    Profile(app): Profile,
    body: Option<Json<Value>>,
    provider: Provider,
) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(body)| body);
    let result = match provider {
        Provider::Libre => libre(&app, &body).await,
        Provider::Google => google::translate(&app, &body).await,
        Provider::Yandex => yandex(&app, &body).await,
        Provider::Lingva => lingva(&app, &body).await,
        Provider::DeepL => deepl(&app, &body).await,
        Provider::OneRing => onering(&app, &body).await,
        Provider::DeepLx => deeplx(&app, &body).await,
        Provider::Bing => bing::translate(&app, &body).await,
    };
    result.unwrap_or_else(|_| status(StatusCode::INTERNAL_SERVER_ERROR))
}

async fn secret(app: &AppState, key: &'static str) -> Result<String, FetchError> {
    let app = app.clone();
    storage::blocking(move || secrets::active_secret(&app, key, None))
        .await
        .map(|value| value.unwrap_or_default())
        .map_err(|error| FetchError::unknown(error.1))
}

fn nonempty<'a>(body: &'a Value, key: &str) -> Option<&'a Value> {
    body.get(key).filter(|value| storage::truthy(value))
}

fn mapped_language(lang: &Value, aliases: &[(&str, &str)]) -> Value {
    aliases
        .iter()
        .find_map(|(alias, spelling)| (lang == *alias).then(|| json!(spelling)))
        .unwrap_or_else(|| lang.clone())
}

async fn fetch_json(
    app: &AppState,
    method: Method,
    url: &str,
    headers: HeaderMap,
    body: Option<Bytes>,
) -> Result<Value, FetchError> {
    let reply = app.model_http.fetch(method, url, headers, body).await?;
    if !reply.status().is_success() {
        return Err(FetchError::unknown(
            "Translation provider rejected the request",
        ));
    }
    let data: Value = reply.json().await.map_err(parse_failure)?;
    if data.is_null() {
        return Err(FetchError::unknown("Missing translation response"));
    }
    Ok(data)
}

fn send_translation(value: Option<Value>) -> Result<Response, FetchError> {
    let Some(value) = value else {
        return Ok(StatusCode::OK.into_response());
    };
    if value.is_number() {
        let code = value
            .as_f64()
            .filter(|code| code.fract() == 0.0 && (100.0..=999.0).contains(code))
            .and_then(|code| StatusCode::from_u16(code as u16).ok())
            .ok_or_else(|| FetchError::unknown("Invalid translation response status"))?;
        return Ok(status(code));
    }
    Ok(send_json_value(value))
}

async fn libre(app: &AppState, body: &Value) -> Result<Response, FetchError> {
    let url = secret(app, "libre_url").await?;
    let (Some(text), Some(lang)) = (nonempty(body, "text"), nonempty(body, "lang")) else {
        return Ok(status(StatusCode::BAD_REQUEST));
    };
    if url.is_empty() {
        return Ok(status(StatusCode::BAD_REQUEST));
    }
    let key = secret(app, "libre").await?;
    let lang = mapped_language(
        lang,
        &[
            ("zh-CN", "zh"),
            ("zh-TW", "zt"),
            ("pt-BR", "pt"),
            ("pt-PT", "pt"),
        ],
    );
    let payload =
        json!({"q": text, "source": "auto", "target": lang, "format": "text", "api_key": key});
    let mut reply = fetch_json(
        app,
        Method::POST,
        &url,
        headers("application/json"),
        Some(json_bytes(&payload)),
    )
    .await?;
    send_translation(reply.get_mut("translatedText").map(Value::take))
}

async fn yandex(app: &AppState, body: &Value) -> Result<Response, FetchError> {
    let (Some(chunks), Some(lang)) = (nonempty(body, "chunks"), nonempty(body, "lang")) else {
        return Ok(status(StatusCode::BAD_REQUEST));
    };
    let lang = mapped_language(lang, &[("pt-PT", "pt"), ("zh-CN", "zh"), ("zh-TW", "zh")]);
    let payload = {
        let mut form = form_urlencoded::Serializer::new(String::new());
        match chunks {
            Value::Array(values) => {
                for chunk in values {
                    form.append_pair("text", &storage::string_coercion(Some(chunk)));
                }
            }
            Value::String(text) => {
                for ch in text.chars() {
                    let mut bytes = [0; 4];
                    form.append_pair("text", ch.encode_utf8(&mut bytes));
                }
            }
            _ => return Err(FetchError::unknown("Invalid Yandex translation chunks")),
        }
        form.append_pair("lang", &storage::string_coercion(Some(&lang)));
        form.finish()
    };
    let url = format!(
        "https://translate.yandex.net/api/v1/tr.json/translate?ucid={}&srv=android&format=text",
        uuid::Uuid::new_v4().simple()
    );
    let reply = fetch_json(
        app,
        Method::POST,
        &url,
        headers(FORM),
        Some(Bytes::from(payload)),
    )
    .await?;
    let values = reply["text"]
        .as_array()
        .ok_or_else(|| FetchError::unknown("Invalid Yandex response text"))?;
    let text = values
        .iter()
        .map(|value| {
            if value.is_null() {
                String::new()
            } else {
                storage::string_coercion(Some(value))
            }
        })
        .collect::<Vec<_>>()
        .join(",");
    send_translation(Some(json!(text)))
}

async fn lingva(app: &AppState, body: &Value) -> Result<Response, FetchError> {
    let base = secret(app, "lingva_url").await?;
    let base = if base.is_empty() {
        "https://lingva.ml/api/v1"
    } else {
        &base
    };
    let (Some(text), Some(lang)) = (nonempty(body, "text"), nonempty(body, "lang")) else {
        return Ok(status(StatusCode::BAD_REQUEST));
    };
    let lang = mapped_language(
        lang,
        &[
            ("zh-CN", "zh"),
            ("zh-TW", "zh"),
            ("pt-BR", "pt"),
            ("pt-PT", "pt"),
        ],
    );
    let lang = lang
        .as_str()
        .ok_or_else(|| FetchError::unknown("Invalid Lingva language"))?;
    let lang = lang.trim_matches('/');
    let encoded = encode_uri_component(&storage::string_coercion(Some(text)));
    let base = base.trim_end_matches('/');
    let url = if lang.is_empty() {
        format!("{base}/auto/{encoded}")
    } else {
        format!("{base}/auto/{lang}/{encoded}")
    };
    let mut reply = fetch_json(app, Method::GET, &url, HeaderMap::new(), None).await?;
    send_translation(reply.get_mut("translation").map(Value::take))
}

async fn deepl(app: &AppState, body: &Value) -> Result<Response, FetchError> {
    let key = secret(app, "deepl").await?;
    let (Some(text), Some(lang)) = (nonempty(body, "text"), nonempty(body, "lang")) else {
        return Ok(status(StatusCode::BAD_REQUEST));
    };
    if key.is_empty() {
        return Ok(status(StatusCode::BAD_REQUEST));
    }
    let lang = mapped_language(lang, &[("zh-CN", "ZH"), ("zh-TW", "ZH")]);
    let payload = {
        let mut form = form_urlencoded::Serializer::new(String::new());
        form.extend_pairs([
            ("text", storage::string_coercion(Some(text))),
            ("target_lang", storage::string_coercion(Some(&lang))),
        ]);
        if lang.as_str().is_some_and(|lang| {
            ["de", "fr", "it", "es", "nl", "ja", "ru", "pt-BR", "pt-PT"].contains(&lang)
        }) {
            let value = catalog::config_json(&app.config, "deepl.formality", json!("default"));
            form.append_pair("formality", &storage::string_coercion(Some(&value)));
        }
        form.finish()
    };
    let url = if body["endpoint"] == "pro" {
        "https://api.deepl.com/v2/translate"
    } else {
        "https://api-free.deepl.com/v2/translate"
    };
    let mut headers = headers(FORM);
    headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    let mut auth = HeaderValue::from_str(&format!("DeepL-Auth-Key {key}"))
        .map_err(|error| FetchError::unknown(error.to_string()))?;
    auth.set_sensitive(true);
    headers.insert(header::AUTHORIZATION, auth);
    let mut reply = fetch_json(app, Method::POST, url, headers, Some(Bytes::from(payload))).await?;
    let translated = reply
        .pointer_mut("/translations/0")
        .filter(|value| !value.is_null())
        .ok_or_else(|| FetchError::unknown("Missing DeepL translation"))?;
    send_translation(translated.get_mut("text").map(Value::take))
}

async fn onering(app: &AppState, body: &Value) -> Result<Response, FetchError> {
    let url = secret(app, "oneringtranslator_url").await?;
    let url = if url.is_empty() {
        "http://127.0.0.1:4990/translate"
    } else {
        &url
    };
    let (Some(text), Some(from), Some(to)) = (
        nonempty(body, "text"),
        nonempty(body, "from_lang"),
        nonempty(body, "to_lang"),
    ) else {
        return Ok(status(StatusCode::BAD_REQUEST));
    };
    let mut url = Url::parse(url).map_err(|_| FetchError::unknown("Invalid OneRing URL"))?;
    url.query_pairs_mut().clear().extend_pairs([
        ("text", storage::string_coercion(Some(text))),
        ("from_lang", storage::string_coercion(Some(from))),
        ("to_lang", storage::string_coercion(Some(to))),
    ]);
    let mut reply = fetch_json(app, Method::GET, url.as_str(), HeaderMap::new(), None).await?;
    send_translation(reply.get_mut("result").map(Value::take))
}

async fn deeplx(app: &AppState, body: &Value) -> Result<Response, FetchError> {
    let url = secret(app, "deeplx_url").await?;
    let url = if url.is_empty() {
        "http://127.0.0.1:1188/translate"
    } else {
        &url
    };
    let (Some(text), Some(lang)) = (nonempty(body, "text"), nonempty(body, "lang")) else {
        return Ok(status(StatusCode::BAD_REQUEST));
    };
    let lang = mapped_language(lang, &[("zh-CN", "ZH"), ("zh-TW", "ZH")]);
    let payload = json!({"text": text, "source_lang": "auto", "target_lang": lang});
    let mut headers = headers("application/json");
    headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    let mut reply = fetch_json(app, Method::POST, url, headers, Some(json_bytes(&payload))).await?;
    send_translation(reply.get_mut("data").map(Value::take))
}
