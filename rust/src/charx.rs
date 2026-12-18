use std::{fs, io, io::Write, path::Path, sync::LazyLock};

use regex::Regex;
use serde_json::Value;

use crate::{
    ApiError, ApiResult,
    card_archive::{CardArchive, normalize_path},
    storage,
};

const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "gif", "apng", "avif", "bmp", "jfif",
];

pub struct Charx<'a> {
    archive: CardArchive<'a>,
    assets: Vec<Asset>,
}

struct Asset {
    path: String,
    extension: String,
    kind: String,
    name: String,
    order: usize,
}

impl<'a> Charx<'a> {
    pub fn open(bytes: &'a [u8]) -> ApiResult<(Value, Self)> {
        let mut archive = CardArchive::open(bytes, true)?;
        let card = archive.json("card.json")?;
        if card.get("spec").is_none() {
            return Err(ApiError::bad("Missing CharX card spec"));
        }
        let assets = card["data"]["assets"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .filter_map(|(order, asset)| {
                let uri = asset["uri"].as_str()?.trim();
                let lower_uri = uri.to_ascii_lowercase();
                let prefix = ["embeded://", "embedded://", "__asset:"]
                    .into_iter()
                    .find(|prefix| lower_uri.starts_with(prefix))?;
                let path = normalize_path(&uri[prefix.len()..])?;
                let extension = asset["ext"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .trim_start_matches('.');
                let extension = if extension.is_empty() {
                    Path::new(&path).extension()?.to_str()?
                } else {
                    extension
                }
                .to_ascii_lowercase();
                if !IMAGE_EXTENSIONS.contains(&extension.as_str()) {
                    return None;
                }
                let kind = asset["type"].as_str().unwrap_or_default().to_lowercase();
                let name = asset["name"].as_str().unwrap_or_default().to_owned();
                Some(Asset {
                    path,
                    extension,
                    kind,
                    name,
                    order,
                })
            })
            .collect();
        Ok((card, Self { archive, assets }))
    }

    pub fn avatar_and_assets(&mut self, profile: &Path, name: &str) -> Option<Vec<u8>> {
        let mut icons = self.assets.iter().filter(|asset| asset.kind == "icon");
        let avatar = icons
            .clone()
            .find(|asset| asset.name.eq_ignore_ascii_case("main"))
            .or_else(|| icons.next())
            .and_then(|asset| self.archive.read(&asset.path).ok().flatten());
        if !name.is_empty() && storage::sanitize_filename(name) == name {
            for asset in &self.assets {
                if !matches!(asset.kind.as_str(), "icon" | "user_icon")
                    && let Err(error) = persist_asset(&mut self.archive, profile, name, asset)
                {
                    eprintln!("Could not save CharX asset: {}", error.1);
                }
            }
        }
        avatar
    }
}

fn persist_asset(
    archive: &mut CardArchive<'_>,
    profile: &Path,
    name: &str,
    asset: &Asset,
) -> ApiResult<()> {
    let Some(bytes) = archive.read(&asset.path)? else {
        return Ok(());
    };
    let (category, directory) = match asset.kind.as_str() {
        "emotion" | "expression" => ("sprite", storage::path(profile, &["characters", name])?),
        "background" => (
            "background",
            storage::path(profile, &["characters", name, "backgrounds"])?,
        ),
        _ => ("misc", storage::path(profile, &["user", "images", name])?),
    };
    let lower_name = asset.name.to_lowercase();
    let stem = match Path::new(&lower_name)
        .extension()
        .and_then(|extension| extension.to_str())
    {
        Some(extension)
            if extension == asset.extension || IMAGE_EXTENSIONS.contains(&extension) =>
        {
            &lower_name[..lower_name.len() - extension.len() - 1]
        }
        _ => &lower_name,
    };
    static NON_ALPHANUMERIC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-z0-9]+").unwrap());
    let separator = if category == "sprite" { '-' } else { '_' };
    let stem = NON_ALPHANUMERIC.replace_all(stem, if separator == '-' { "-" } else { "_" });
    let normalized = storage::sanitize_filename(stem.trim_matches(separator));
    let base = if normalized.is_empty() {
        format!("{category}-{}", asset.order)
    } else {
        normalized
    };
    let filename = format!("{base}.{}", asset.extension);
    let target = storage::path(&directory, &[&filename])?;
    storage::atomic_write(&target, |file| file.write_all(&bytes))?;
    if category != "misc" {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            if path != target
                && entry.file_type()?.is_file()
                && path.file_stem().is_some_and(|stem| stem == base.as_str())
            {
                match fs::remove_file(path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
    }
    Ok(())
}
