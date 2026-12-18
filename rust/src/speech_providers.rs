use std::io::Write as _;

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Multipart, multipart::MultipartRejection},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::Value;

use crate::{
    AppState,
    accounts::Profile,
    files::decode_base64,
    model_compat::{headers, json_bytes, status},
    secrets, storage,
};

const ELEVENLABS_API: &str = "https://api.elevenlabs.io/v1";
const ELEVENLABS_SECRET: &str = "api_key_elevenlabs";
const AZURE_SECRET: &str = "api_key_azure_tts";

type ProviderResult<T> = Result<T, StatusCode>;

#[derive(Clone, Copy)]
enum ElevenLabsRoute {
    Voices,
    VoiceSettings,
    Synthesize,
    History,
    HistoryAudio,
    AddVoice,
}

pub fn routes() -> Router<AppState> {
    use ElevenLabsRoute::{AddVoice, History, HistoryAudio, Synthesize, VoiceSettings, Voices};

    let mut router = Router::new()
        .route("/api/azure/list", post(azure_list))
        .route("/api/azure/generate", post(azure_generate))
        .route("/api/speech/elevenlabs/recognize", post(recognize));
    for (path, route) in [
        ("voices", Voices),
        ("voice-settings", VoiceSettings),
        ("synthesize", Synthesize),
        ("history", History),
        ("history-audio", HistoryAudio),
        ("voices/add", AddVoice),
    ] {
        router = router.route(
            &format!("/api/speech/elevenlabs/{path}"),
            post(
                move |Profile(app): Profile, body: Option<Json<Value>>| async move {
                    let body = body.map_or(Value::Null, |Json(body)| body);
                    elevenlabs(app, route, body).await.unwrap_or_else(status)
                },
            ),
        );
    }
    router
}

async fn credential_headers(
    app: &AppState,
    key: &'static str,
    name: &'static str,
    missing: StatusCode,
) -> ProviderResult<HeaderMap> {
    let app = app.clone();
    let key = tokio::task::spawn_blocking(move || secrets::active_secret(&app, key, None))
        .await
        .map_err(internal)?
        .map_err(internal)?
        .filter(|key| !key.is_empty())
        .ok_or(missing)?;
    let mut key = HeaderValue::from_str(&key).map_err(internal)?;
    key.set_sensitive(true);
    let mut headers = HeaderMap::new();
    headers.insert(name, key);
    Ok(headers)
}

async fn elevenlabs_headers(app: &AppState) -> ProviderResult<HeaderMap> {
    credential_headers(
        app,
        ELEVENLABS_SECRET,
        "xi-api-key",
        StatusCode::BAD_REQUEST,
    )
    .await
}

async fn upstream(
    app: &AppState,
    method: Method,
    url: &str,
    headers: HeaderMap,
    body: Option<Bytes>,
) -> ProviderResult<reqwest::Response> {
    let response = app
        .model_http
        .fetch(method, url, headers, body)
        .await
        .map_err(internal)?;
    if !response.status().is_success() {
        return Err(StatusCode::INTERNAL_SERVER_ERROR);
    }
    Ok(response)
}

async fn json_response(upstream: reqwest::Response) -> ProviderResult<Response> {
    let value = upstream.json::<Value>().await.map_err(internal)?;
    // Express res.json uses the same media type as the other JSON endpoints.
    Ok((headers("application/json; charset=utf-8"), Json(value)).into_response())
}

async fn elevenlabs(
    app: AppState,
    route: ElevenLabsRoute,
    body: Value,
) -> ProviderResult<Response> {
    use ElevenLabsRoute::{AddVoice, History, HistoryAudio, Synthesize, VoiceSettings, Voices};

    let mut headers = elevenlabs_headers(&app).await?;
    let (method, path, request) = match route {
        Voices => (Method::GET, "voices".to_owned(), None),
        VoiceSettings => (Method::GET, "voices/settings/default".to_owned(), None),
        History => (Method::GET, "history".to_owned(), None),
        HistoryAudio => {
            let id = required(&body, "historyItemId")?;
            (Method::GET, format!("history/{id}/audio"), None)
        }
        Synthesize => {
            let id = required(&body, "voiceId")?;
            if !storage::truthy(&body["request"]) {
                return Err(StatusCode::BAD_REQUEST);
            }
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            (
                Method::POST,
                format!("text-to-speech/{id}"),
                Some(json_bytes(&body["request"])),
            )
        }
        AddVoice => {
            let body = voice_upload(&body)?.finish(&mut headers)?;
            (Method::POST, "voices/add".to_owned(), Some(body))
        }
    };
    let response = upstream(
        &app,
        method,
        &format!("{ELEVENLABS_API}/{path}"),
        headers,
        request,
    )
    .await?;
    if matches!(route, HistoryAudio | Synthesize) {
        return Ok((
            response.status(),
            self::headers("audio/mpeg"),
            Body::from_stream(response.bytes_stream()),
        )
            .into_response());
    }
    json_response(response).await
}

async fn recognize(
    Profile(app): Profile,
    parts: Result<Multipart, MultipartRejection>,
) -> Response {
    async {
        let mut headers = elevenlabs_headers(&app).await?;
        let mut parts = parts.map_err(|_| StatusCode::BAD_REQUEST)?;
        let mut file = None;
        let mut model = None;
        while let Some(part) = parts
            .next_field()
            .await
            .map_err(|_| StatusCode::BAD_REQUEST)?
        {
            match part.name() {
                Some("avatar") if part.file_name().is_some_and(|name| !name.is_empty()) => {
                    if file.is_some() {
                        return Err(StatusCode::INTERNAL_SERVER_ERROR);
                    }
                    file = Some(part.bytes().await.map_err(|_| StatusCode::BAD_REQUEST)?);
                }
                Some("model") if part.file_name().is_none() => {
                    if model.is_some() {
                        return Err(StatusCode::INTERNAL_SERVER_ERROR);
                    }
                    model = Some(part.text().await.map_err(|_| StatusCode::BAD_REQUEST)?);
                }
                _ => {}
            }
        }
        let file = file.ok_or(StatusCode::BAD_REQUEST)?;
        let mut form = SpeechForm::new();
        form.part("file", Some(("audio.wav", "audio/wav")), &file);
        form.part(
            "model_id",
            None,
            model.as_deref().unwrap_or("undefined").as_bytes(),
        );
        let body = form.finish(&mut headers)?;
        let url = format!("{ELEVENLABS_API}/speech-to-text");
        json_response(upstream(&app, Method::POST, &url, headers, Some(body)).await?).await
    }
    .await
    .unwrap_or_else(status)
}

fn voice_upload(body: &Value) -> ProviderResult<SpeechForm> {
    let mut form = SpeechForm::new();
    for (name, default) in [
        ("name", "Custom Voice"),
        ("description", "Uploaded via SillyTavern"),
        ("labels", ""),
    ] {
        let value = &body[name];
        let value = if storage::truthy(value) {
            match value {
                Value::String(value) => value.clone(),
                Value::Number(_) => storage::string_coercion(Some(value)),
                _ => return Err(StatusCode::INTERNAL_SERVER_ERROR),
            }
        } else {
            default.to_owned()
        };
        form.part(name, None, value.as_bytes());
    }
    match &body["files"] {
        Value::Array(files) => {
            for file in files {
                let Some((mime, encoded)) = file
                    .as_str()
                    .and_then(|file| file.strip_prefix("data:"))
                    .filter(|file| !file.contains(['\r', '\n', '\u{2028}', '\u{2029}']))
                    .and_then(|file| file.rsplit_once(";base64,"))
                    .filter(|(mime, encoded)| !mime.is_empty() && !encoded.is_empty())
                else {
                    continue;
                };
                let filename = format!("audio.{}", audio_extension(mime));
                let contents = decode_base64(encoded).map_err(internal)?;
                form.part("files", Some((&filename, mime)), &contents);
            }
        }
        Value::String(_) => {}
        files if !storage::truthy(files) => {}
        _ => return Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
    Ok(form)
}

fn audio_extension(mime: &str) -> &str {
    let mime = mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match mime.as_str() {
        // mime-types uses these as its first registered extensions.
        "audio/mpeg" => "mpga",
        "audio/mp4" | "audio/x-m4a" => "m4a",
        "audio/ogg" => "oga",
        "audio/webm" => "weba",
        "audio/aac" => "adts",
        "audio/flac" => "wav",
        _ => mime_guess::get_mime_extensions_str(&mime)
            .and_then(|extensions| extensions.first().copied())
            .unwrap_or("wav"),
    }
}

struct SpeechForm {
    boundary: String,
    body: Vec<u8>,
}

impl SpeechForm {
    fn new() -> Self {
        Self {
            boundary: format!(
                "--------------------------{}",
                uuid::Uuid::new_v4().simple()
            ),
            body: Vec::new(),
        }
    }

    fn part(&mut self, name: &str, file: Option<(&str, &str)>, contents: &[u8]) {
        write!(
            self.body,
            "--{}\r\nContent-Disposition: form-data; name=\"{name}\"",
            self.boundary
        )
        .expect("writing to a byte buffer cannot fail");
        if let Some((filename, mime)) = file {
            write!(
                self.body,
                "; filename=\"{filename}\"\r\nContent-Type: {mime}"
            )
            .expect("writing to a byte buffer cannot fail");
        }
        self.body.extend_from_slice(b"\r\n\r\n");
        self.body.extend_from_slice(contents);
        self.body.extend_from_slice(b"\r\n");
    }

    fn finish(mut self, headers: &mut HeaderMap) -> ProviderResult<Bytes> {
        let content_type = format!("multipart/form-data; boundary={}", self.boundary);
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(&content_type).map_err(internal)?,
        );
        write!(self.body, "--{}--\r\n", self.boundary)
            .expect("writing to a byte buffer cannot fail");
        Ok(Bytes::from(self.body))
    }
}

fn required(body: &Value, key: &str) -> ProviderResult<String> {
    body.get(key)
        .filter(|value| storage::truthy(value))
        .map(|value| storage::string_coercion(Some(value)))
        .ok_or(StatusCode::BAD_REQUEST)
}

fn azure_url(region: &str, path: &str) -> ProviderResult<String> {
    if !crate::model_compat::valid_host_label(region) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(format!(
        "https://{region}.tts.speech.microsoft.com/cognitiveservices/{path}"
    ))
}

async fn azure_headers(app: &AppState) -> ProviderResult<HeaderMap> {
    credential_headers(
        app,
        AZURE_SECRET,
        "ocp-apim-subscription-key",
        StatusCode::FORBIDDEN,
    )
    .await
}

async fn azure_list(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    async {
        let headers = azure_headers(&app).await?;
        let body = body.map_or(Value::Null, |Json(body)| body);
        let url = azure_url(body["region"].as_str().unwrap_or_default(), "voices/list")?;
        json_response(upstream(&app, Method::GET, &url, headers, None).await?).await
    }
    .await
    .unwrap_or_else(status)
}

fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

async fn azure_generate(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    async {
        let mut headers = azure_headers(&app).await?;
        let body = body.map_or(Value::Null, |Json(body)| body);
        let text = required(&body, "text")?;
        let voice = required(&body, "voice")?;
        let url = azure_url(body["region"].as_str().unwrap_or_default(), "v1")?;
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/ssml+xml"));
        headers.insert("x-microsoft-outputformat", HeaderValue::from_static("webm-24khz-16bit-mono-opus"));
        let lang = voice.splitn(3, '-').take(2).collect::<Vec<_>>().join("-");
        let text = escape_xml(&text);
        let voice = escape_xml(&voice);
        let lang = escape_xml(&lang);
        let ssml = format!(
            "<speak version='1.0' xmlns='http://www.w3.org/2001/10/synthesis' xml:lang='{lang}'><voice xml:lang='{lang}' name='{voice}'>{text}</voice></speak>"
        );
        let response = upstream(&app, Method::POST, &url, headers, Some(Bytes::from(ssml))).await?;
        let audio = response.bytes().await.map_err(internal)?;
        Ok((self::headers("audio/ogg"), audio).into_response())
    }
    .await
    .unwrap_or_else(status)
}

fn internal<T>(_: T) -> StatusCode {
    StatusCode::INTERNAL_SERVER_ERROR
}
