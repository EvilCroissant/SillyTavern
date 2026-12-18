use std::{
    fs::{self, File},
    io::{self, Seek},
    path::Path,
};

use axum::{
    Extension, Json,
    body::Body,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::Value;
use tokio_util::io::ReaderStream;
use zip::{ZipWriter, write::SimpleFileOptions};

use crate::{ApiResult, catalog, storage};

use super::{Identity, account_result, admin, body_error, error, get_user};

pub(super) async fn download(
    Extension(identity): Extension<Identity>,
    body: Option<Json<Value>>,
) -> Response {
    let app = identity.app.clone();
    if !catalog::config_bool(&app.config, "backups.allowFullDataBackup", true) {
        return error(StatusCode::FORBIDDEN, "Full data backup is disabled");
    }
    let Some(Json(body)) = body.filter(|Json(body)| {
        body["handle"]
            .as_str()
            .is_some_and(|handle| !handle.is_empty())
    }) else {
        return body_error();
    };
    if !identity.can_edit(&body) {
        return error(StatusCode::FORBIDDEN, "Unauthorized");
    }
    account_result(
        storage::blocking(move || {
            let handle = body["handle"].as_str().unwrap_or_default();
            if !identity.is_self(&body) && get_user(&app.data_root, handle)?.is_none() {
                return Ok(admin::missing_user());
            }
            let data = app.accounts.data_for(&app.data_root, handle)?;
            let _write = data.writes.blocking_lock();
            let include_secrets = catalog::config_bool(&app.config, "allowKeysExposure", false);
            let mut archive = ZipWriter::new(tempfile::tempfile()?);
            archive_directory(&mut archive, &data.profile, "", include_secrets)?;
            let mut file = archive.finish().map_err(io::Error::other)?;
            file.rewind()?;
            let timestamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
            let filename = format!("{handle}-{timestamp}.zip");
            let disposition = format!("attachment; filename=\"{filename}\"");
            let body = Body::from_stream(ReaderStream::new(tokio::fs::File::from_std(file)));
            Ok((
                [
                    (header::CONTENT_TYPE, "application/zip"),
                    (header::CONTENT_DISPOSITION, &disposition),
                ],
                body,
            )
                .into_response())
        })
        .await,
    )
}

fn archive_directory(
    archive: &mut ZipWriter<File>,
    directory: &Path,
    prefix: &str,
    include_secrets: bool,
) -> ApiResult<()> {
    let mut entries: Vec<_> = fs::read_dir(directory)?.collect::<io::Result<_>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    for entry in entries {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !include_secrets
            && (prefix.is_empty() && name == "secrets.json"
                || prefix == "backups/"
                    && name.starts_with("secrets_migration_")
                    && name.ends_with(".json"))
        {
            continue;
        }
        let entry_name = format!("{prefix}{name}");
        let kind = entry.file_type()?;
        if kind.is_dir() {
            let child = format!("{entry_name}/");
            archive
                .add_directory(&child, options)
                .map_err(io::Error::other)?;
            archive_directory(archive, &entry.path(), &child, include_secrets)?;
        } else if kind.is_file() {
            let mut input = File::open(entry.path())?;
            archive
                .start_file(
                    &entry_name,
                    options.large_file(input.metadata()?.len() >= u64::from(u32::MAX)),
                )
                .map_err(io::Error::other)?;
            io::copy(&mut input, archive)?;
        }
    }
    Ok(())
}
