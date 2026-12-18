use std::{
    io::Cursor,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    extract::{OriginalUri, Request},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use image::{ImageFormat, ImageReader, imageops::FilterType};
use serde_json::{Value, json};
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::{AppState, catalog, model_compat::status, storage};

const SKIPPED_EXTENSIONS: &[&str] = &["apng", "mp4", "webm", "avi", "mkv", "flv", "gif"];

pub fn routes() -> Router<AppState> {
    Router::new().route("/thumbnail", get(thumbnail))
}

async fn thumbnail(
    crate::accounts::Profile(app): crate::accounts::Profile,
    OriginalUri(uri): OriginalUri,
    request: Request,
) -> Response {
    let parameters: Vec<_> =
        url::form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes()).collect();
    let value = |name: &str| {
        let matching: Vec<_> = parameters.iter().filter(|(key, _)| key == name).collect();
        (matching.len() == 1).then(|| matching[0].1.as_ref())
    };
    let (Some(file), Some(kind)) = (value("file"), value("type")) else {
        return status(StatusCode::BAD_REQUEST);
    };
    let original_folder = match kind {
        "bg" => "backgrounds",
        "avatar" => "characters",
        "persona" => "User Avatars",
        _ => return status(StatusCode::BAD_REQUEST),
    };
    if storage::sanitize_filename(file) != file {
        return status(StatusCode::FORBIDDEN);
    }
    let Some(original) = safe_path(&app, original_folder, file) else {
        return status(StatusCode::NOT_FOUND);
    };
    let user_agent = request
        .headers()
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let enabled = catalog::config_bool(&app.config, "thumbnails.enabled", true);
    let extension = Path::new(file)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let animated = value("animated") == Some("true");
    if !enabled
        || extension == "gif"
        || (animated && SKIPPED_EXTENSIONS.contains(&extension.as_str()))
    {
        return serve_file(&original, request, &user_agent).await;
    }

    let Some(cached) = safe_path(
        &app,
        &format!("thumbnails/{}", thumbnail_folder(kind)),
        file,
    ) else {
        return status(StatusCode::NOT_FOUND);
    };
    if cached_is_current(&original, &cached).await {
        return serve_file(&cached, request, &user_agent).await;
    }

    if SKIPPED_EXTENSIONS.contains(&extension.as_str()) {
        return serve_file(&original, request, &user_agent).await;
    }
    let bytes = match tokio::fs::read(&original).await {
        Ok(bytes) => bytes,
        Err(_) => return status(StatusCode::NOT_FOUND),
    };
    if is_animated(&extension, &bytes) {
        return serve_file(&original, request, &user_agent).await;
    }

    let dimensions = catalog::config_json(
        &app.config,
        "thumbnails.dimensions",
        json!({"bg": [160, 90], "avatar": [96, 144], "persona": [96, 144]}),
    );
    let (width, height) = image_dimensions(&dimensions[kind]).unwrap_or(match kind {
        "bg" => (160, 90),
        _ => (96, 144),
    });
    let png = catalog::config_text(&app.config, "thumbnails.format")
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("png"));
    let quality = catalog::config_number(&app.config, "thumbnails.quality", 95.0)
        .trunc()
        .clamp(1.0, 100.0) as u8;
    let kind = kind.to_owned();
    let generated = tokio::task::spawn_blocking(move || {
        process_image(&bytes, &kind, width, height, png, quality)
    })
    .await;
    let Ok(Ok(thumbnail)) = generated else {
        return serve_file(&original, request, &user_agent).await;
    };
    let destination = cached.clone();
    let write_result = storage::blocking(move || {
        let parent = destination
            .parent()
            .ok_or_else(|| crate::ApiError::internal("Thumbnail path has no parent"))?;
        std::fs::create_dir_all(parent)?;
        storage::atomic_write(&destination, |writer| {
            std::io::Write::write_all(writer, &thumbnail)
        })?;
        Ok(())
    })
    .await;
    if write_result.is_err() {
        return serve_file(&original, request, &user_agent).await;
    }
    serve_file(&cached, request, &user_agent).await
}

fn thumbnail_folder(kind: &str) -> &'static str {
    match kind {
        "bg" => "bg",
        "avatar" => "avatar",
        _ => "persona",
    }
}

fn safe_path(app: &crate::App, folder: &str, filename: &str) -> Option<PathBuf> {
    let mut components = folder.split('/').collect::<Vec<_>>();
    components.push(filename);
    storage::safe_path(&app.user_data.profile, &components).ok()
}

fn image_dimensions(value: &Value) -> Option<(u32, u32)> {
    let dimensions = value.as_array()?;
    let width = storage::number_coercion(dimensions.first());
    let height = storage::number_coercion(dimensions.get(1));
    if !width.is_finite() || !height.is_finite() || width < 1.0 || height < 1.0 {
        return None;
    }
    Some((width as u32, height as u32))
}

async fn cached_is_current(original: &Path, cached: &Path) -> bool {
    let Ok(cached_metadata) = tokio::fs::metadata(cached).await else {
        return false;
    };
    if !cached_metadata.is_file() || !valid_image(cached).await {
        return false;
    }
    let Ok(original_metadata) = tokio::fs::metadata(original).await else {
        return true;
    };
    let Some(original_modified) = original_metadata.modified().ok() else {
        return true;
    };
    original_modified <= changed_time(&cached_metadata)
}

fn changed_time(metadata: &std::fs::Metadata) -> SystemTime {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let seconds = metadata.ctime();
        let nanoseconds = metadata.ctime_nsec();
        if seconds >= 0 {
            return UNIX_EPOCH
                + std::time::Duration::from_secs(seconds as u64)
                + std::time::Duration::from_nanos(nanoseconds.max(0) as u64);
        }
    }
    metadata.modified().unwrap_or(UNIX_EPOCH)
}

async fn valid_image(path: &Path) -> bool {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        ImageReader::open(path)
            .and_then(ImageReader::with_guessed_format)
            .and_then(|reader| reader.into_dimensions().map_err(std::io::Error::other))
            .is_ok()
    })
    .await
    .unwrap_or(false)
}

pub(crate) fn is_animated(extension: &str, bytes: &[u8]) -> bool {
    let header = &bytes[..bytes.len().min(200)];
    match extension {
        "webp" => header
            .windows(4)
            .any(|part| part == b"ANIM" || part == b"ANMF"),
        "png" => header.windows(4).any(|part| part == b"acTL"),
        "apng" => true,
        _ => false,
    }
}

pub(crate) fn invalidate(app: &crate::App, kind: &str, filename: &str) -> std::io::Result<()> {
    let folder = match kind {
        "bg" => "bg",
        "avatar" => "avatar",
        "persona" => "persona",
        _ => return Err(std::io::Error::other("Invalid thumbnail type")),
    };
    let filename = storage::sanitize_filename(filename);
    let path = storage::safe_path(&app.user_data.profile, &["thumbnails", folder, &filename])?;
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn process_image(
    bytes: &[u8],
    kind: &str,
    width: u32,
    height: u32,
    png: bool,
    quality: u8,
) -> Result<Vec<u8>, String> {
    let image = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| error.to_string())?
        .decode()
        .map_err(|error| error.to_string())?;
    let (width, height) = if kind == "bg" {
        let ratio = image.width() as f64 / image.height().max(1) as f64;
        let area = width as f64 * height as f64;
        (
            (area * ratio).sqrt().round().max(1.0) as u32,
            (area / ratio).sqrt().round().max(1.0) as u32,
        )
    } else {
        (width, height)
    };
    let image = image.resize_to_fill(width, height, FilterType::Triangle);
    let mut output = Vec::new();
    if png {
        image
            .write_to(&mut Cursor::new(&mut output), ImageFormat::Png)
            .map_err(|error| error.to_string())?;
    } else {
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut output, quality)
            .encode_image(&image)
            .map_err(|error| error.to_string())?;
    }
    Ok(output)
}

async fn serve_file(path: &Path, mut request: Request, user_agent: &str) -> Response {
    let Ok(metadata) = tokio::fs::metadata(path).await else {
        return status(StatusCode::NOT_FOUND);
    };
    if !metadata.is_file() {
        return status(StatusCode::NOT_FOUND);
    }
    if user_agent.to_ascii_lowercase().contains("firefox")
        && mime_guess::from_path(path)
            .first_raw()
            .is_some_and(|mime| mime.starts_with("image/"))
    {
        request.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("must-understand, no-store"),
        );
    }
    match ServeFile::new(path).oneshot(request).await {
        Ok(response) => response.into_response(),
        Err(error) => {
            eprintln!("{error}");
            status(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}
