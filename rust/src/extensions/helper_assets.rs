use std::{
    collections::VecDeque,
    fs::Metadata,
    path::{Path, PathBuf},
    sync::Mutex,
};

use axum::{
    body::Bytes,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use tokio::io::AsyncReadExt;

use crate::storage;

use super::{
    ExtensionState,
    assets::{matches_etag, version},
    helper,
};

#[derive(Default)]
pub struct HelperCache(Mutex<VecDeque<(PathBuf, Entry)>>);

#[derive(Clone)]
struct Entry {
    revision: (String, String),
    script: Option<(Bytes, HeaderValue)>,
}

const MAX_SCRIPT: u64 = 8 * 1024 * 1024;
const MAX_MANIFEST: u64 = 65_536;

pub async fn serve(
    headers: &HeaderMap,
    state: &ExtensionState,
    file: &Path,
    metadata: &Metadata,
    private: bool,
) -> Option<Response> {
    if !state.clean_helper_events || metadata.len() > MAX_SCRIPT || file.file_name()? != "index.js"
    {
        return None;
    }
    let dist = file.parent()?;
    if dist.file_name()? != "dist" {
        return None;
    }
    let manifest = storage::safe_path(dist.parent()?, &["manifest.json"]).ok()?;
    let manifest_metadata = tokio::fs::metadata(&manifest).await.ok()?;
    if !manifest_metadata.is_file() || manifest_metadata.len() > MAX_MANIFEST {
        return None;
    }
    let file = tokio::fs::canonicalize(file).await.ok()?;
    let revision = (version(metadata), version(&manifest_metadata));
    let entry = state
        .helper_entries
        .entry(&file, &manifest, revision)
        .await?;
    let (script, tag) = entry.script?;
    let mut response = if matches_etag(headers, tag.to_str().ok()?) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        (
            [(
                header::CONTENT_TYPE,
                "application/javascript; charset=utf-8",
            )],
            script,
        )
            .into_response()
    };
    let headers = response.headers_mut();
    headers.insert(header::ETAG, tag);
    if state.cache_assets {
        let cache = if private {
            "private, no-cache"
        } else {
            "public, no-cache"
        };
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    }
    if private {
        headers.append(header::VARY, HeaderValue::from_static("Cookie"));
    }
    Some(response)
}

impl HelperCache {
    async fn entry(
        &self,
        file: &Path,
        manifest: &Path,
        revision: (String, String),
    ) -> Option<Entry> {
        let existing = self
            .0
            .lock()
            .unwrap()
            .iter()
            .find(|(path, entry)| path == file && entry.revision == revision)
            .map(|(_, entry)| entry.clone());
        if existing.is_some() {
            return existing;
        }
        let manifest_json: serde_json::Value =
            serde_json::from_slice(&read_bounded(manifest, MAX_MANIFEST).await?).ok()?;
        if manifest_json["homePage"] != "https://github.com/N0VI028/JS-Slash-Runner"
            || manifest_json["js"] != "dist/index.js"
        {
            return None;
        }
        let bytes = read_bounded(file, MAX_SCRIPT).await?;
        let script =
            tokio::task::spawn_blocking(move || helper::adapt(&String::from_utf8_lossy(&bytes)))
                .await
                .ok()?;
        let metadata = tokio::fs::metadata(file).await.ok()?;
        let manifest_metadata = tokio::fs::metadata(manifest).await.ok()?;
        if revision != (version(&metadata), version(&manifest_metadata)) {
            return None;
        }
        let script = script.and_then(|body| {
            let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
            digest.update(file.to_string_lossy().as_bytes());
            digest.update(body.as_bytes());
            let hash = digest.finish();
            let tag: String = hash
                .as_ref()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let tag = HeaderValue::from_str(&format!(r#""{tag}""#)).ok()?;
            Some((Bytes::from(body), tag))
        });
        let entry = Entry { revision, script };
        let mut cache = self.0.lock().unwrap();
        if cache.len() >= 4 {
            cache.pop_front();
        }
        if let Some((_, old)) = cache.iter_mut().find(|(path, _)| path == file) {
            *old = entry.clone();
        } else {
            cache.push_back((file.to_owned(), entry.clone()));
        }
        Some(entry)
    }
}

async fn read_bounded(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    tokio::fs::File::open(path)
        .await
        .ok()?
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}
