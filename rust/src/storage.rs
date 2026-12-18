use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use chrono::{DateTime, Local, SecondsFormat, Utc};
use ring::digest::{self, SHA256};
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::{ApiError, ApiResult};

pub fn safe_path(parent: &Path, components: &[&str]) -> io::Result<PathBuf> {
    let mut path = parent.to_path_buf();
    for component in components {
        if component.is_empty()
            || matches!(*component, "." | "..")
            || component.contains(['/', '\\', '\0', ':'])
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Invalid path component",
            ));
        }
        path.push(component);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Unexpected symbolic link",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(path)
}

pub fn path(parent: &Path, components: &[&str]) -> ApiResult<PathBuf> {
    safe_path(parent, components).map_err(|error| {
        if error.kind() == io::ErrorKind::PermissionDenied {
            ApiError::bad("Invalid file path")
        } else {
            error.into()
        }
    })
}

pub fn string<'a>(body: &'a Value, key: &str) -> ApiResult<&'a str> {
    body.get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| ApiError::bad("Missing or invalid request field"))
}

pub fn sanitize_filename(name: &str) -> String {
    sanitize_filename_with(name, "")
}

pub(crate) fn sanitize_filename_with(name: &str, replacement: &str) -> String {
    let mut sanitized = String::with_capacity(name.len());
    for ch in name.chars() {
        if matches!(ch, '\x00'..='\x1f' | '\u{0080}'..='\u{009f}' | '/' | '?' | '<' | '>' | '\\' | ':' | '*' | '|' | '"')
        {
            sanitized.push_str(replacement);
        } else {
            sanitized.push(ch);
        }
    }
    let mut name = sanitized;
    // Match sanitize-filename's reserved names before stripping trailing spaces.
    let reserved = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let device = matches!(reserved.as_str(), "con" | "prn" | "aux" | "nul")
        || (reserved.len() == 4
            && (reserved.starts_with("com") || reserved.starts_with("lpt"))
            && reserved.as_bytes()[3].is_ascii_digit());
    if device {
        return replacement.to_owned();
    }
    let trimmed = name.trim_end_matches(['.', ' ']).len();
    if trimmed != name.len() {
        name.truncate(trimmed);
        name.push_str(replacement);
    }
    if name.len() > 255 {
        let mut end = 255;
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name.truncate(end);
    }
    name
}

pub fn string_coercion(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::String(value)) => value.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                if item.is_null() {
                    String::new()
                } else {
                    string_coercion(Some(item))
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
        Some(Value::Number(value))
            if value.is_f64()
                && value
                    .as_f64()
                    .is_some_and(|n| n.fract() == 0.0 && n.abs() < 1e21) =>
        {
            format!("{:.0}", value.as_f64().unwrap() + 0.0)
        }
        Some(value) => value.to_string(),
    }
}

pub fn number_coercion(value: Option<&Value>) -> f64 {
    match value {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Bool(value)) => u8::from(*value).into(),
        Some(Value::Number(value)) => value.as_f64().unwrap_or(f64::NAN),
        Some(value) => {
            let text = string_coercion(Some(value));
            let text = text.trim();
            if text.is_empty() {
                0.0
            } else {
                text.parse().unwrap_or(f64::NAN)
            }
        }
    }
}

pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|n| n != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

pub fn sha256_hex(input: &[u8]) -> String {
    let mut hex = String::with_capacity(64);
    for byte in digest::digest(&SHA256, input).as_ref() {
        use std::fmt::Write as _;
        write!(&mut hex, "{byte:02x}").expect("writing to a string cannot fail");
    }
    hex
}

pub fn list(dir: &Path, extension: &str) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && let Ok(name) = entry.file_name().into_string()
            && Path::new(&name).extension().and_then(|ext| ext.to_str()) == Some(extension)
        {
            files.push(name);
        }
    }
    files.sort();
    Ok(files)
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    serde_json::from_reader(BufReader::new(File::open(path)?)).map_err(io::Error::other)
}

pub fn atomic_write(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<&mut File>) -> io::Result<()>,
) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("File has no parent"))?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    {
        let mut writer = BufWriter::new(temp.as_file_mut());
        write(&mut writer)?;
        writer.flush()?;
    }
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}

pub fn write_json(path: &Path, value: &Value) -> io::Result<()> {
    atomic_write(path, |writer| {
        serde_json::to_writer(writer, value).map_err(io::Error::other)
    })
}

pub fn write_pretty_json(path: &Path, value: &Value) -> io::Result<()> {
    use serde::Serialize;
    use serde_json::ser::PrettyFormatter;

    atomic_write(path, |writer| {
        let mut serializer =
            serde_json::Serializer::with_formatter(writer, PrettyFormatter::with_indent(b"    "));
        value.serialize(&mut serializer).map_err(io::Error::other)
    })
}

pub async fn blocking<T: Send + 'static>(
    task: impl FnOnce() -> ApiResult<T> + Send + 'static,
) -> ApiResult<T> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(ApiError::internal)?
}

pub fn millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn humanized_date_time(time: SystemTime) -> String {
    DateTime::<Local>::from(time)
        .format("%Y-%m-%d@%Hh%Mm%Ss%3fms")
        .to_string()
}

pub fn iso_date(time: SystemTime) -> String {
    DateTime::<Utc>::from(time).to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn initialize(root: &Path, profile: &Path) -> io::Result<()> {
    seed_content(root, profile, false)
}

pub fn initialize_with_settings(root: &Path, profile: &Path) -> io::Result<()> {
    seed_content(root, profile, true)
}

pub fn create_profile_directories(profile: &Path) -> io::Result<()> {
    fs::create_dir_all(profile)?;
    for directory in [
        "thumbnails/bg",
        "thumbnails/avatar",
        "thumbnails/persona",
        "worlds",
        "user/images",
        "User Avatars",
        "groups",
        "group chats",
        "chats",
        "characters",
        "backgrounds",
        "NovelAI Settings",
        "KoboldAI Settings",
        "OpenAI Settings",
        "TextGen Settings",
        "themes",
        "movingUI",
        "extensions",
        "instruct",
        "context",
        "QuickReplies",
        "assets",
        "user/workflows",
        "user/files",
        "vectors",
        "backups",
        "sysprompt",
        "reasoning",
    ] {
        fs::create_dir_all(safe_path(
            profile,
            &directory.split('/').collect::<Vec<_>>(),
        )?)?;
    }
    Ok(())
}

fn seed_content(root: &Path, profile: &Path, force_settings: bool) -> io::Result<()> {
    let content = root.join("default/content");
    let index: Vec<Value> = read_json(&content.join("index.json"))?;
    fs::create_dir_all(profile)?;
    let log_path = safe_path(profile, &["content.log"])?;
    let log = match fs::read_to_string(&log_path) {
        Ok(log) => log,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let mut seeded: BTreeSet<String> = log.lines().map(str::to_owned).collect();
    let mut updated = false;
    for item in index {
        let Some(file) = item["filename"].as_str() else {
            continue;
        };
        if seeded.contains(file) && !(force_settings && item["type"] == "settings") {
            continue;
        }
        let dir = match item["type"].as_str() {
            Some("settings") => "",
            Some("character") | Some("sprites") => "characters",
            Some("theme") => "themes",
            Some("background") => "backgrounds",
            Some("world") => "worlds",
            Some("avatar") => "User Avatars",
            Some("workflow") => "user/workflows",
            Some("moving_ui") => "movingUI",
            Some("quick_replies") => "QuickReplies",
            Some("openai_preset") => "OpenAI Settings",
            Some("novel_preset") => "NovelAI Settings",
            Some("textgen_preset") => "TextGen Settings",
            Some("kobold_preset") => "KoboldAI Settings",
            Some("instruct") => "instruct",
            Some("context") => "context",
            Some("sysprompt") => "sysprompt",
            Some("reasoning") => "reasoning",
            _ => continue,
        };
        let Some(name) = Path::new(file).file_name().and_then(|part| part.to_str()) else {
            continue;
        };
        let destination = if dir.is_empty() {
            safe_path(profile, &[name])?
        } else {
            let mut parts: Vec<_> = dir.split('/').collect();
            parts.push(name);
            safe_path(profile, &parts)?
        };
        seed_asset(&content.join(file), &destination)?;
        updated |= seeded.insert(file.to_owned());
    }
    if updated {
        atomic_write(&log_path, |output| {
            for file in seeded {
                writeln!(output, "{file}")?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn seed_asset(source: &Path, destination: &Path) -> io::Result<()> {
    if source.is_dir() {
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let name = entry.file_name();
            if let Some(name) = name.to_str() {
                seed_asset(&entry.path(), &safe_path(destination, &[name])?)?;
            }
        }
    } else if !destination.exists() {
        let mut source = File::open(source)?;
        atomic_write(destination, |output| {
            io::copy(&mut source, output).map(|_| ())
        })?;
    }
    Ok(())
}
