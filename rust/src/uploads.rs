use std::sync::Arc;

use axum::{
    body::Body,
    extract::{DefaultBodyLimit, FromRequest, Multipart, Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::{Html, IntoResponse, Response},
};
use futures_util::StreamExt;
use tokio::{
    fs::File,
    io::{AsyncSeekExt, AsyncWriteExt},
    sync::Mutex,
};
use tokio_util::io::ReaderStream;
use tower::{Layer, ServiceExt};

use crate::{AppState, catalog, model_compat};

const MEBIBYTE: u64 = 1024 * 1024;

pub async fn middleware(State(app): State<AppState>, request: Request, next: Next) -> Response {
    let multipart = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("multipart/form-data")
        });
    if !multipart {
        return DefaultBodyLimit::max(500 * 1024 * 1024)
            .layer(next)
            .oneshot(request)
            .await
            .unwrap();
    }
    let max_mb = catalog::config_number(&app.config, "uploads.maxFileSizeMb", 500.0);
    let file_limit = if max_mb > 0.0 {
        (max_mb * MEBIBYTE as f64) as u64
    } else {
        u64::MAX
    };
    let length = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    // Only requests that could exceed a per-field limit need a preflight pass.
    let request = if length.is_some_and(|size| size <= file_limit.min(500 * MEBIBYTE)) {
        request
    } else {
        match check_fields(request, file_limit, max_mb).await {
            Ok(request) => request,
            Err(response) => return response,
        }
    };
    // Multipart limits apply to each part. The 500 MiB JSON limit would
    // otherwise reject valid files together with their form envelope.
    next.run(request).await
}

fn upload_error(error: impl std::fmt::Display) -> Response {
    eprintln!("Multipart upload failed: {error}");
    model_compat::status(StatusCode::INTERNAL_SERVER_ERROR)
}

async fn check_fields(request: Request, file_limit: u64, max_mb: f64) -> Result<Request, Response> {
    let (parts, body) = request.into_parts();
    let file = tempfile::tempfile().map_err(upload_error)?;
    let spool = Arc::new(Mutex::new(File::from_std(file)));
    let writer = spool.clone();
    let stream = body.into_data_stream().then(move |chunk| {
        let writer = writer.clone();
        async move {
            let bytes = chunk.map_err(std::io::Error::other)?;
            writer.lock().await.write_all(&bytes).await?;
            Ok::<_, std::io::Error>(bytes)
        }
    });
    let check = Request::from_parts(parts.clone(), Body::from_stream(stream));
    let mut fields = Multipart::from_request(check, &())
        .await
        .map_err(upload_error)?;
    while let Some(mut field) = fields.next_field().await.map_err(upload_error)? {
        let is_file = field.file_name().is_some();
        let mut size = 0;
        while let Some(chunk) = field.chunk().await.map_err(upload_error)? {
            size += chunk.len() as u64;
            if is_file && size > file_limit {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    Html(format!(
                        "The file is larger than the upload limit of {max_mb} MB."
                    )),
                )
                    .into_response());
            }
            if !is_file && size > 500 * MEBIBYTE {
                return Err(model_compat::status(StatusCode::INTERNAL_SERVER_ERROR));
            }
        }
    }
    drop(fields);
    let mut file = Arc::try_unwrap(spool)
        .expect("multipart reader released")
        .into_inner();
    file.rewind().await.map_err(upload_error)?;
    Ok(Request::from_parts(
        parts,
        Body::from_stream(ReaderStream::new(file)),
    ))
}
