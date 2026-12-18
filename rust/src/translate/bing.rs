use std::{
    sync::LazyLock,
    time::{Duration, SystemTime},
};

use axum::{
    body::Bytes,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::Mutex;
use url::form_urlencoded;

use crate::{
    AppState,
    model_compat::{headers, parse_failure, status},
    model_http::FetchError,
    storage,
};

use super::{FORM, mapped_language, nonempty, send_translation};

static LANGUAGES: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../vendor/bing-translate-api/languages.json"
    ))
    .expect("valid bundled Bing languages")
});
static CONFIG: LazyLock<BingConfig> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../vendor/bing-translate-api/config.json"))
        .expect("valid bundled Bing config")
});
const ROOT: &str = "https://bing.com";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BingConfig {
    user_agent: String,
    ept_langs: Vec<String>,
    #[serde(rename = "maxEPTTextLen")]
    max_ept_text_len: usize,
    max_text_len: usize,
    #[serde(rename = "maxTextLenCN")]
    max_text_len_cn: usize,
}

#[derive(Default)]
enum State {
    #[default]
    Empty,
    Ready(Session),
    Failed,
}

#[derive(Default)]
pub struct Bing(Mutex<State>);

struct Session {
    root: String,
    ig: String,
    iid: String,
    token: String,
    key: String,
    expires_at: f64,
    count: u64,
}

struct Translation {
    url: String,
    referer: String,
    token: String,
    key: String,
    retries: u8,
}

pub(super) async fn translate(app: &AppState, body: &Value) -> Result<Response, FetchError> {
    let (Some(text), Some(lang)) = (nonempty(body, "text"), nonempty(body, "lang")) else {
        return Ok(status(StatusCode::BAD_REQUEST));
    };
    let text = text
        .as_str()
        .ok_or_else(|| FetchError::unknown("Invalid Bing translation input"))?;
    let text =
        text.trim_matches(|ch: char| ch == '\u{feff}' || (ch.is_whitespace() && ch != '\u{0085}'));
    if text.is_empty() {
        return Ok(StatusCode::OK.into_response());
    }
    let lang = mapped_language(
        lang,
        &[("zh-CN", "zh-Hans"), ("zh-TW", "zh-Hant"), ("pt-BR", "pt")],
    );
    let (request, lang) = {
        let mut state = app.bing.0.lock().await;
        let session = session(app, &mut state).await?;
        let lang = lang
            .as_str()
            .and_then(language_code)
            .ok_or_else(|| FetchError::unknown("Unsupported Bing language"))?;
        let length = text.encode_utf16().count();
        (session.translation(length, lang)?, lang)
    };
    request.translate(app, text, lang).await
}

fn language_code(language: &str) -> Option<&str> {
    if language.eq_ignore_ascii_case("auto-detect") {
        return Some("en");
    }
    if LANGUAGES.get(language).is_some() {
        return Some(language);
    }
    let lower = language.to_lowercase();
    LANGUAGES.as_object()?.iter().find_map(|(code, name)| {
        let matches = code.to_lowercase() == lower
            || name
                .as_str()
                .is_some_and(|name| name.to_lowercase() == lower);
        matches.then_some(code.as_str())
    })
}

async fn session<'a>(app: &AppState, state: &'a mut State) -> Result<&'a mut Session, FetchError> {
    let root = match &*state {
        State::Empty => Some(ROOT.to_owned()),
        State::Ready(session) if storage::millis(SystemTime::now()) as f64 > session.expires_at => {
            Some(session.root.clone())
        }
        _ => None,
    };
    if let Some(root) = root {
        *state = match fetch_session(app, &root).await {
            Ok(session) => State::Ready(session),
            Err(_) => State::Failed,
        };
    }
    match state {
        State::Ready(session) => Ok(session),
        _ => Err(FetchError::unknown(
            "Failed to initialize Bing translation session",
        )),
    }
}

async fn fetch_session(app: &AppState, root: &str) -> Result<Session, FetchError> {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::USER_AGENT,
        HeaderValue::from_str(&CONFIG.user_agent).expect("valid Bing user agent"),
    );
    let url = format!("{root}/translator");
    let reply = fetch_with_retry(app, Method::GET, &url, headers, None, 3).await?;
    let host = reply
        .url()
        .host_str()
        .filter(|host| {
            *host == "bing.com"
                || host.strip_suffix(".bing.com").is_some_and(|subdomain| {
                    !subdomain.is_empty()
                        && subdomain
                            .bytes()
                            .all(|ch| ch.is_ascii_alphanumeric() || ch == b'_')
                })
        })
        .ok_or_else(|| FetchError::unknown("Invalid Bing translator host"))?;
    let root = format!("https://{host}");
    let html = reply.text().await.map_err(parse_failure)?;
    parse_session(&html, root)
}

fn parse_session(html: &str, root: String) -> Result<Session, FetchError> {
    static IG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"IG:"([^"]+)""#).unwrap());
    static IID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"data-iid="([^"]+)""#).unwrap());
    static TOKEN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"params_AbusePreventionHelper\s?=\s?([^\]]+\])").unwrap());
    let find = |field: &Regex| {
        field
            .captures(html)
            .and_then(|field| field.get(1))
            .map(|field| field.as_str())
            .ok_or_else(|| FetchError::unknown("Missing Bing session data"))
    };
    let ig = find(&IG)?.to_owned();
    let iid = find(&IID)?.to_owned();
    let params: Vec<Value> = serde_json::from_str(find(&TOKEN)?)
        .map_err(|_| FetchError::unknown("Invalid Bing session data"))?;
    let [key, token, interval, ..] = params.as_slice() else {
        return Err(FetchError::unknown("Incomplete Bing session data"));
    };
    if ![key, token, interval].into_iter().all(storage::truthy) {
        return Err(FetchError::unknown("Incomplete Bing session data"));
    }
    let expires_at = storage::number_coercion(Some(key)) + storage::number_coercion(Some(interval));
    Ok(Session {
        root,
        ig,
        iid,
        expires_at,
        count: 0,
        key: storage::string_coercion(Some(key)),
        token: storage::string_coercion(Some(token)),
    })
}

impl Session {
    fn translation(&mut self, length: usize, lang: &str) -> Result<Translation, FetchError> {
        let ept =
            length <= CONFIG.max_ept_text_len && CONFIG.ept_langs.iter().any(|code| code == lang);
        let limit = if self.root == "https://cn.bing.com" {
            CONFIG.max_text_len_cn
        } else {
            CONFIG.max_text_len
        };
        if !ept && length > limit {
            return Err(FetchError::unknown(
                "Bing translation input exceeds the supported length",
            ));
        }
        let url = format!(
            "{}/ttranslatev3?isVertical=1&&IG={}&IID={}",
            self.root, self.ig, self.iid
        );
        let (url, retries) = if ept {
            self.count += 1;
            (
                format!("{url}.{}&ref=TThis&edgepdftranslator=1", self.count),
                0,
            )
        } else {
            (url, 3)
        };
        Ok(Translation {
            url,
            retries,
            referer: format!("{}/translator", self.root),
            token: self.token.clone(),
            key: self.key.clone(),
        })
    }
}

impl Translation {
    async fn translate(
        self,
        app: &AppState,
        text: &str,
        lang: &str,
    ) -> Result<Response, FetchError> {
        let mut headers = headers(FORM);
        headers.insert(
            header::USER_AGENT,
            HeaderValue::from_str(&CONFIG.user_agent).expect("valid Bing user agent"),
        );
        headers.insert(
            header::REFERER,
            HeaderValue::from_str(&self.referer)
                .map_err(|error| FetchError::unknown(error.to_string()))?,
        );
        let reply = self
            .request(app, text, lang, headers.clone(), false)
            .await?;
        let content_type = reply
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| FetchError::unknown("Missing Bing response content type"))?;
        let gendered = reply
            .headers()
            .get("isgenderdebiasedtranslation")
            .is_some_and(|value| !value.is_empty());
        if content_type.contains("application/json") {
            let mut reply: Value = reply.json().await.map_err(parse_failure)?;
            ensure_translation_allowed(&reply)?;
            let translated = reply
                .pointer_mut("/0/translations/0")
                .filter(|translation| !translation.is_null())
                .ok_or_else(|| FetchError::unknown("Missing Bing translation"))?;
            return send_translation(translated.get_mut("text").map(Value::take));
        }
        if gendered {
            headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
            let reply = self.request(app, text, lang, headers, true).await?;
            let mut reply: Value = reply.json().await.map_err(parse_failure)?;
            ensure_translation_allowed(&reply)?;
            return send_translation(reply.get_mut("masculineTranslation").map(Value::take));
        }
        Ok(StatusCode::OK.into_response())
    }

    async fn request(
        &self,
        app: &AppState,
        text: &str,
        lang: &str,
        headers: HeaderMap,
        gendered: bool,
    ) -> Result<reqwest::Response, FetchError> {
        let body = {
            let mut form = form_urlencoded::Serializer::new(String::new());
            form.extend_pairs([
                ("fromLang", "auto-detect"),
                ("text", text),
                ("token", &self.token),
                ("key", &self.key),
                ("to", lang),
                ("tryFetchingGenderDebiasedTranslations", "true"),
            ]);
            if gendered {
                form.append_pair("isGenderDebiasViewPresent", "true");
            }
            Bytes::from(form.finish())
        };
        fetch_with_retry(
            app,
            Method::POST,
            &self.url,
            headers,
            Some(body),
            self.retries,
        )
        .await
    }
}

fn ensure_translation_allowed(reply: &Value) -> Result<(), FetchError> {
    if reply.is_null()
        || storage::truthy(&reply["ShowCaptcha"])
        || reply["StatusCode"] == 401
        || storage::truthy(&reply["statusCode"])
    {
        return Err(FetchError::unknown("Bing rejected the translation request"));
    }
    Ok(())
}

async fn fetch_with_retry(
    app: &AppState,
    method: Method,
    url: &str,
    headers: HeaderMap,
    body: Option<Bytes>,
    retries: u8,
) -> Result<reqwest::Response, FetchError> {
    for attempt in 0..=retries {
        let result = app
            .model_http
            .fetch(method.clone(), url, headers.clone(), body.clone())
            .await;
        match result {
            Ok(reply) if reply.status().is_success() => return Ok(reply),
            Ok(reply) if attempt < retries => {
                let Some(delay) = http_retry_delay(&reply, attempt) else {
                    return Err(FetchError::unknown("Bing rejected the request"));
                };
                tokio::time::sleep(delay).await;
            }
            Ok(_) => return Err(FetchError::unknown("Bing rejected the request")),
            Err(error)
                if attempt < retries
                    && matches!(
                        error.code,
                        "ETIMEDOUT"
                            | "ECONNRESET"
                            | "ECONNREFUSED"
                            | "EADDRINUSE"
                            | "ENOTFOUND"
                            | "EPIPE"
                            | "ENETUNREACH"
                            | "EAI_AGAIN"
                    ) =>
            {
                tokio::time::sleep(exponential_delay(attempt)).await;
            }
            Err(error) => return Err(error),
        }
    }
    Err(FetchError::unknown("Bing retry limit exceeded"))
}

fn http_retry_delay(reply: &reqwest::Response, attempt: u8) -> Option<Duration> {
    let status = reply.status().as_u16();
    if !matches!(
        status,
        408 | 413 | 429 | 500 | 502 | 503 | 504 | 521 | 522 | 524
    ) {
        return None;
    }
    if matches!(status, 413 | 429 | 503)
        && let Some(header) = reply
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|header| header.to_str().ok())
    {
        if let Ok(seconds) = header.parse::<f64>()
            && seconds.is_finite()
            && seconds > 0.0
        {
            return Duration::try_from_secs_f64(seconds).ok();
        }
        if let Ok(time) = chrono::DateTime::parse_from_rfc2822(header)
            && let Ok(delay) = time.signed_duration_since(chrono::Utc::now()).to_std()
        {
            return Some(delay);
        }
    }
    (status != 413).then(|| exponential_delay(attempt))
}

fn exponential_delay(attempt: u8) -> Duration {
    let jitter = (uuid::Uuid::new_v4().as_u128() % 100) as u64;
    Duration::from_millis((1_000 << attempt) + jitter)
}
