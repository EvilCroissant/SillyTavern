use std::{
    collections::HashMap,
    io::{Cursor, Read},
};

use serde_json::Value;
use zip::ZipArchive;

use crate::{ApiError, ApiResult};

pub struct CardArchive<'a> {
    zip: ZipArchive<Cursor<&'a [u8]>>,
    entries: HashMap<String, usize>,
}

impl<'a> CardArchive<'a> {
    pub fn open(bytes: &'a [u8], skip_prefix: bool) -> ApiResult<Self> {
        let bytes = if skip_prefix {
            bytes
                .windows(4)
                .position(|bytes| bytes == b"PK\x03\x04")
                .map_or(bytes, |start| &bytes[start..])
        } else {
            bytes
        };
        let zip = ZipArchive::new(Cursor::new(bytes)).map_err(ApiError::internal)?;
        let mut entries = HashMap::new();
        for (index, name) in zip.file_names().enumerate() {
            if let Ok(name) = name
                && let Some(path) = normalize_path(&name)
            {
                entries.entry(path).or_insert(index);
            }
        }
        Ok(Self { zip, entries })
    }

    pub fn read(&mut self, path: &str) -> ApiResult<Option<Vec<u8>>> {
        let Some(index) = normalize_path(path).and_then(|path| self.entries.get(&path).copied())
        else {
            return Ok(None);
        };
        let entry = self.zip.by_index(index).map_err(ApiError::internal)?;
        if !entry.is_file() {
            return Ok(None);
        }
        const LIMIT: u64 = 500 * 1024 * 1024;
        if entry.size() > LIMIT {
            return Err(ApiError::bad("Character archive entry is too large"));
        }
        let mut bytes = Vec::new();
        entry.take(LIMIT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > LIMIT {
            return Err(ApiError::bad("Character archive entry is too large"));
        }
        Ok(Some(bytes))
    }

    pub fn json(&mut self, path: &str) -> ApiResult<Value> {
        let bytes = self
            .read(path)?
            .ok_or_else(|| ApiError::bad("Missing character archive entry"))?;
        serde_json::from_slice(&bytes).map_err(ApiError::internal)
    }
}

pub fn normalize_path(path: &str) -> Option<String> {
    let path = path.trim().replace('\\', "/");
    let mut components = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                components.pop()?;
            }
            part => components.push(part),
        }
    }
    let name = components.join("/");
    (!name.is_empty() && !name.starts_with("..")).then_some(name)
}
