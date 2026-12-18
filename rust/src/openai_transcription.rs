use std::io::Write as _;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Multipart, multipart::MultipartRejection},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::post,
};
use base64::{display::Base64Display, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use crate::{
    AppState,
    accounts::Profile,
    model_compat::{headers, status},
    secrets, storage,
};

#[derive(Clone, Copy)]
enum Provider {
    Multipart {
        key: &'static str,
        url: &'static str,
    },
    Chutes,
}

pub fn routes() -> Router<AppState> {
    use Provider::{Chutes, Multipart as UpstreamMultipart};

    let mut router = Router::new();
    for (path, provider) in [
        (
            "/api/openai/transcribe-audio",
            UpstreamMultipart {
                key: "api_key_openai",
                url: "https://api.openai.com/v1/audio/transcriptions",
            },
        ),
        (
            "/api/openai/groq/transcribe-audio",
            UpstreamMultipart {
                key: "api_key_groq",
                url: "https://api.groq.com/openai/v1/audio/transcriptions",
            },
        ),
        (
            "/api/openai/mistral/transcribe-audio",
            UpstreamMultipart {
                key: "api_key_mistralai",
                url: "https://api.mistral.ai/v1/audio/transcriptions",
            },
        ),
        (
            "/api/openai/zai/transcribe-audio",
            UpstreamMultipart {
                key: "api_key_zai",
                url: "https://api.z.ai/api/paas/v4/audio/transcriptions",
            },
        ),
        ("/api/openai/chutes/transcribe-audio", Chutes),
    ] {
        router = router.route(
            path,
            post(
                move |Profile(app): Profile, parts: Result<Multipart, MultipartRejection>| async move {
                    transcribe(app, provider, parts).await.unwrap_or_else(IntoResponse::into_response)
                },
            ),
        );
    }
    router
}

async fn transcribe(
    app: AppState,
    provider: Provider,
    parts: Result<Multipart, MultipartRejection>,
) -> Result<Response, TranscriptionError> {
    let key = match provider {
        Provider::Multipart { key, .. } => key,
        Provider::Chutes => "api_key_chutes",
    };
    let profile = app.clone();
    let secret = storage::blocking(move || secrets::active_secret(&profile, key, None))
        .await
        .map_err(TranscriptionError::internal)?
        .filter(|secret| !secret.is_empty())
        .ok_or(TranscriptionError::BadRequest)?;
    let mut authorization =
        HeaderValue::from_str(&format!("Bearer {secret}")).map_err(TranscriptionError::internal)?;
    authorization.set_sensitive(true);
    let mut request_headers = HeaderMap::new();
    request_headers.insert(header::AUTHORIZATION, authorization);

    let mut parts = parts.map_err(TranscriptionError::bad_request)?;
    let boundary = matches!(provider, Provider::Multipart { .. }).then(|| {
        format!(
            "--------------------------{}",
            uuid::Uuid::new_v4().simple()
        )
    });
    let upload = read_upload(&mut parts, boundary.as_deref()).await?;
    let model = upload.model.as_deref().unwrap_or("undefined");
    let (url, content_type, body) = match provider {
        Provider::Multipart { url, .. } => {
            let boundary = boundary
                .as_deref()
                .expect("multipart provider has a boundary");
            let mut body = upload.audio;
            write!(body, "\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n")
                .expect("writing to a byte buffer cannot fail");
            if let Some(language) = upload.language.filter(|value| !value.is_empty()) {
                write!(body, "--{boundary}\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\n{language}\r\n")
                    .expect("writing to a byte buffer cannot fail");
            }
            write!(body, "--{boundary}--\r\n").expect("writing to a byte buffer cannot fail");
            (
                url.to_owned(),
                format!("multipart/form-data; boundary={boundary}"),
                Bytes::from(body),
            )
        }
        Provider::Chutes => {
            let url = chutes_url(model)?;
            let audio = Base64Display::new(&upload.audio, &STANDARD);
            let body = format!(r#"{{"audio_b64":"{audio}"}}"#);
            (url, "application/json".to_owned(), Bytes::from(body))
        }
    };
    request_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&content_type).map_err(TranscriptionError::internal)?,
    );
    let upstream = app
        .model_http
        .fetch(Method::POST, &url, request_headers, Some(body))
        .await
        .map_err(TranscriptionError::internal)?;
    if !upstream.status().is_success() {
        let body = upstream
            .text()
            .await
            .map_err(TranscriptionError::internal)?;
        return Ok((StatusCode::INTERNAL_SERVER_ERROR, Html(body)).into_response());
    }
    let body = upstream
        .text()
        .await
        .map_err(TranscriptionError::internal)?;
    let value: Value = serde_json::from_str(body.strip_prefix('\u{feff}').unwrap_or(&body))
        .map_err(TranscriptionError::internal)?;
    let value = match provider {
        Provider::Multipart { .. } => value,
        Provider::Chutes => {
            let Some(chunks) = value.as_array() else {
                return Ok(status(StatusCode::INTERNAL_SERVER_ERROR));
            };
            let mut text = String::new();
            for chunk in chunks {
                if chunk.is_null() {
                    return Err(TranscriptionError::Internal);
                }
                if let Some(value) = chunk.get("text").filter(|value| storage::truthy(value)) {
                    match value {
                        Value::String(value) => text.push_str(value),
                        value => text.push_str(&storage::string_coercion(Some(value))),
                    }
                }
            }
            let text = text.trim_matches(|character: char| {
                (character.is_whitespace() && character != '\u{0085}') || character == '\u{feff}'
            });
            json!({"text": text})
        }
    };
    Ok((headers("application/json; charset=utf-8"), Json(value)).into_response())
}

#[derive(Default)]
struct Upload {
    audio: Vec<u8>,
    model: Option<String>,
    language: Option<String>,
}

async fn read_upload(
    parts: &mut Multipart,
    boundary: Option<&str>,
) -> Result<Upload, TranscriptionError> {
    let mut upload = Upload::default();
    let mut file_seen = false;
    while let Some(mut part) = parts
        .next_field()
        .await
        .map_err(TranscriptionError::bad_request)?
    {
        match (part.name(), part.file_name()) {
            (Some("avatar"), Some(filename)) if !filename.is_empty() && !file_seen => {
                file_seen = true;
                if let Some(boundary) = boundary {
                    // Collect the audio directly into the outbound multipart body.
                    write!(upload.audio, "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n")
                        .expect("writing to a byte buffer cannot fail");
                }
                while let Some(chunk) = part
                    .chunk()
                    .await
                    .map_err(TranscriptionError::bad_request)?
                {
                    upload.audio.extend_from_slice(&chunk);
                }
            }
            (_, Some(filename)) if !filename.is_empty() => {
                return Err(TranscriptionError::Internal);
            }
            (Some("model"), None) if upload.model.is_none() => {
                upload.model = Some(part.text().await.map_err(TranscriptionError::bad_request)?);
            }
            (Some("language"), None) if boundary.is_some() && upload.language.is_none() => {
                upload.language = Some(part.text().await.map_err(TranscriptionError::bad_request)?);
            }
            (Some("model"), None) => return Err(TranscriptionError::Internal),
            (Some("language"), None) if boundary.is_some() => {
                return Err(TranscriptionError::Internal);
            }
            _ => {}
        }
    }
    if !file_seen {
        return Err(TranscriptionError::BadRequest);
    }
    Ok(upload)
}

fn chutes_url(model: &str) -> Result<String, TranscriptionError> {
    // The model is a subdomain selected by the client, and receives the Chutes key.
    if model.is_empty()
        || !model.split('.').all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
    {
        return Err(TranscriptionError::Internal);
    }
    Ok(format!("https://{model}.chutes.ai/transcribe"))
}

enum TranscriptionError {
    BadRequest,
    Internal,
}

impl TranscriptionError {
    fn bad_request<T>(_: T) -> Self {
        Self::BadRequest
    }

    fn internal<T>(_: T) -> Self {
        Self::Internal
    }
}

impl IntoResponse for TranscriptionError {
    fn into_response(self) -> Response {
        match self {
            Self::BadRequest => status(StatusCode::BAD_REQUEST),
            Self::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html("Internal server error"),
            )
                .into_response(),
        }
    }
}
