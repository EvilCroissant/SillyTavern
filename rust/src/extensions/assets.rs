use std::{
    fs::Metadata,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use axum::{
    Extension,
    extract::{Path as UrlPath, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::{
    AppState,
    accounts::{self, Identity},
    storage,
};

use super::{GLOBAL, SYSTEM, helper_assets, not_found};

pub async fn asset(
    State(app): State<AppState>,
    identity: Option<Extension<Identity>>,
    UrlPath(path): UrlPath<String>,
    mut request: Request,
) -> Response {
    let third_party = path.strip_prefix("third-party/");
    let read = matches!(*request.method(), Method::GET | Method::HEAD);
    if !read && third_party.is_none() {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let public_base = if third_party.is_some() {
        GLOBAL
    } else {
        SYSTEM
    };
    let relative = third_party.unwrap_or(&path);
    let parts: Vec<_> = relative.trim_end_matches('/').split('/').collect();
    // Only GET and HEAD are public. Other methods use the authenticated
    // profile first, even when the same extension is also installed globally.
    if read && let Some((file, metadata)) = locate(app.root.join(public_base), &parts).await {
        if third_party.is_some()
            && let Some(response) =
                helper_assets::serve(request.headers(), &app.extensions, &file, &metadata, false)
                    .await
        {
            return response;
        }
        return serve(
            request,
            &file,
            &metadata,
            false,
            app.extensions.cache_assets,
        )
        .await;
    }
    let Some(Extension(identity)) = identity else {
        return accounts::forbidden();
    };
    if third_party.is_none() {
        return crate::api_not_found(State(app)).await;
    }
    if !app.extensions.enabled {
        return not_found();
    }
    if parts.iter().any(|part| matches!(*part, "." | "..")) {
        return accounts::forbidden();
    }
    if !read {
        *request.method_mut() = Method::GET;
    }
    if let Some((file, metadata)) =
        locate(identity.app.user_data.profile.join("extensions"), &parts).await
    {
        if let Some(response) =
            helper_assets::serve(request.headers(), &app.extensions, &file, &metadata, true).await
        {
            return response;
        }
        return serve(request, &file, &metadata, true, app.extensions.cache_assets).await;
    }
    if !read && let Some((file, metadata)) = locate(app.root.join(GLOBAL), &parts).await {
        return serve(request, &file, &metadata, false, false).await;
    }
    not_found()
}

async fn locate(base: PathBuf, parts: &[&str]) -> Option<(PathBuf, Metadata)> {
    if parts.iter().any(|part| part.starts_with('.')) {
        return None;
    }
    let file = storage::safe_path(&base, parts).ok()?;
    let metadata = tokio::fs::metadata(&file).await.ok()?;
    if metadata.is_file() {
        return Some((file, metadata));
    }
    None
}

async fn serve(
    mut request: Request,
    file: &Path,
    metadata: &Metadata,
    private: bool,
    cache_assets: bool,
) -> Response {
    let private_cache = private && cache_assets;
    let tag = if private_cache {
        let identity = file.to_string_lossy();
        let version = version(metadata);
        format!(
            r#""{}""#,
            storage::sha256_hex(format!("{identity}{version}").as_bytes())
        )
    } else {
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |time| time.as_millis());
        format!(r#"W/"{:x}-{:x}""#, metadata.len(), modified)
    };
    let matched = matches_etag(request.headers(), &tag);
    if private_cache || request.headers().contains_key(header::IF_NONE_MATCH) {
        request.headers_mut().remove(header::IF_MODIFIED_SINCE);
    }
    if private_cache {
        request.headers_mut().remove(header::IF_UNMODIFIED_SINCE);
    }
    let mut response = if matched {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        match ServeFile::new(file).oneshot(request).await {
            Ok(response) => response.into_response(),
            Err(error) => match error {},
        }
    };
    if response.status().is_success() || response.status() == StatusCode::NOT_MODIFIED {
        let headers = response.headers_mut();
        if let Ok(tag) = HeaderValue::from_str(&tag) {
            headers.insert(header::ETAG, tag);
        }
        let cache = match (private, cache_assets) {
            (true, true) => "private, no-cache",
            (false, true) => "public, no-cache",
            (_, false) => "public, max-age=0",
        };
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
        if private_cache {
            headers.remove(header::LAST_MODIFIED);
            headers.append(header::VARY, HeaderValue::from_static("Cookie"));
        }
    }
    response
}

pub(super) fn matches_etag(headers: &HeaderMap, tag: &str) -> bool {
    if headers
        .get(header::CACHE_CONTROL)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .any(|directive| directive.trim().eq_ignore_ascii_case("no-cache"))
        })
    {
        return false;
    }
    let tag = tag.strip_prefix("W/").unwrap_or(tag);
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|value| value == "*" || value.strip_prefix("W/").unwrap_or(value) == tag)
}

#[cfg(unix)]
pub(super) fn version(stat: &Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    const NANOS: i128 = 1_000_000_000;
    let modified = i128::from(stat.mtime()) * NANOS + i128::from(stat.mtime_nsec());
    let changed = i128::from(stat.ctime()) * NANOS + i128::from(stat.ctime_nsec());
    format!(
        "{}:{}:{}:{modified}:{changed}",
        stat.dev(),
        stat.ino(),
        stat.len()
    )
}

#[cfg(not(unix))]
pub(super) fn version(stat: &Metadata) -> String {
    format!(
        "{}:{:?}:{:?}",
        stat.len(),
        stat.modified().ok(),
        stat.created().ok()
    )
}
