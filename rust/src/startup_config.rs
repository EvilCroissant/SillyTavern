use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

use serde_yaml::{Mapping, Value};

use crate::{Args, catalog};

const MIGRATIONS: &[(&str, &str)] = &[
    ("disableThumbnails", "thumbnails.enabled"),
    ("thumbnailsQuality", "thumbnails.quality"),
    ("avatarThumbnailsPng", "thumbnails.format"),
    ("disableChatBackup", "backups.chat.enabled"),
    ("numberOfBackups", "backups.common.numberOfBackups"),
    ("maxTotalChatBackups", "backups.chat.maxTotalBackups"),
    (
        "chatBackupThrottleInterval",
        "backups.chat.throttleInterval",
    ),
    ("enableExtensions", "extensions.enabled"),
    ("enableExtensionsAutoUpdate", "extensions.autoUpdate"),
    (
        "extras.disableAutoDownload",
        "extensions.models.autoDownload",
    ),
    (
        "extras.classificationModel",
        "extensions.models.classification",
    ),
    ("extras.captioningModel", "extensions.models.captioning"),
    ("extras.embeddingModel", "extensions.models.embedding"),
    ("extras.speechToTextModel", "extensions.models.speechToText"),
    ("extras.textToSpeechModel", "extensions.models.textToSpeech"),
    ("minLogLevel", "logging.minLogLevel"),
    ("cardsCacheCapacity", "performance.memoryCacheCapacity"),
    ("autorun", "browserLaunch.enabled"),
    ("autorunHostname", "browserLaunch.hostname"),
    ("autorunPortOverride", "browserLaunch.port"),
    ("avoidLocalhost", "browserLaunch.avoidLocalhost"),
    ("autheliaAuth", "sso.autheliaAuth"),
    ("authentikAuth", "sso.authentikAuth"),
    (
        "privateAddressWhitelist.enabled",
        "privateAddressWhitelist.mode",
    ),
];

pub fn environment_value(key: &str) -> Option<String> {
    if let Ok(value) = env::var(environment_key(key)) {
        return Some(value);
    }
    let &(old, _) = MIGRATIONS.iter().find(|(_, new)| *new == key)?;
    let value = env::var(environment_key(old))
        .ok()
        .filter(|s| !s.is_empty())?;
    if old == "privateAddressWhitelist.enabled" {
        return Some(value);
    }
    let value = match value.trim().to_ascii_lowercase().as_str() {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        _ => Value::String(value),
    };
    Some(as_text(&migrate_value(old, value)))
}

fn as_text(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| serde_json::to_string(value).unwrap_or_default())
}

fn migrate_value(old: &str, value: Value) -> Value {
    let enabled = !matches!(value, Value::Null | Value::Bool(false))
        && value.as_str() != Some("")
        && value.as_f64() != Some(0.0);
    match old {
        "disableThumbnails" | "disableChatBackup" | "extras.disableAutoDownload" => {
            Value::Bool(!enabled)
        }
        "avatarThumbnailsPng" => Value::String(if enabled { "png" } else { "jpg" }.into()),
        "cardsCacheCapacity" => Value::String(format!("{}mb", as_text(&value))),
        "privateAddressWhitelist.enabled" => Value::String("auto".into()),
        _ => value,
    }
}

fn migrate_config(config: &mut Value) {
    for &(old, new) in MIGRATIONS {
        let mut keys = old.split('.');
        let key = keys.next_back().unwrap();
        let Some(map) = keys
            .try_fold(&mut *config, |node, key| node.get_mut(key))
            .and_then(Value::as_mapping_mut)
        else {
            continue;
        };
        let Some(value) = map.remove(key) else {
            continue;
        };
        let mut target = &mut *config;
        for part in new.split('.') {
            if !target.is_mapping() {
                *target = Value::Mapping(Mapping::new());
            }
            target = &mut target[part];
        }
        *target = migrate_value(old, value);
    }
}

fn environment_key(key: &str) -> String {
    format!("SILLYTAVERN_{}", key.replace('.', "_").to_ascii_uppercase())
}

pub fn paths(args: &Args) -> io::Result<(PathBuf, Option<PathBuf>)> {
    let global = args.global == Some(true);
    let global_directory = if global {
        let directory = global_data_directory()?;
        if args
            .config_path
            .as_ref()
            .is_some_and(|path| !path.as_os_str().is_empty())
        {
            eprintln!(
                "{}",
                crate::startup_report::yellow(
                    "Warning: \"--config-path\" argument is ignored in global mode"
                )
            );
        }
        if args
            .data_root
            .as_ref()
            .is_some_and(|path| !path.as_os_str().is_empty())
        {
            eprintln!(
                "{}",
                crate::startup_report::yellow(
                    "Warning: \"--data-root\" argument is ignored in global mode"
                )
            );
        }
        Some(directory)
    } else {
        None
    };
    let config_path = global_directory
        .as_ref()
        .map(|directory| directory.join("config.yaml"))
        .or_else(|| args.config_path.clone())
        .unwrap_or_else(|| PathBuf::from("config.yaml"));
    let config_path = std::path::absolute(config_path)?;
    Ok((
        config_path,
        global_directory
            .map(|directory| directory.join("data"))
            .or_else(|| args.data_root.clone()),
    ))
}

pub fn data_directory(root: &Path, config: &Value, data_path: Option<PathBuf>) -> PathBuf {
    root.join(
        data_path
            .or_else(|| catalog::config_text(config, "dataRoot").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("data")),
    )
}

pub fn load(root: &Path, args: &Args) -> io::Result<(Value, PathBuf, PathBuf)> {
    let (config_path, data_path) = paths(args)?;
    let default_path = root.join("default/config.yaml");
    println!(
        "Using config path: {}",
        crate::startup_report::green(config_path.to_string_lossy())
    );
    let config = load_file(&config_path, &default_path)?;
    let data_root = data_directory(root, &config, data_path);
    Ok((config, data_root, config_path))
}

fn global_data_directory() -> io::Result<PathBuf> {
    let home =
        || env::home_dir().ok_or_else(|| io::Error::other("Could not locate the home directory"));
    let location = |name| {
        env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(target_os = "macos") {
        Ok(home()?.join("Library/Application Support/SillyTavern"))
    } else if cfg!(windows) {
        let local = match location("LOCALAPPDATA") {
            Some(path) => path,
            None => home()?.join("AppData/Local"),
        };
        Ok(local.join("SillyTavern/Data"))
    } else {
        let local = match location("XDG_DATA_HOME") {
            Some(path) => path,
            None => home()?.join(".local/share"),
        };
        Ok(local.join("SillyTavern"))
    }
}

fn parse(input: &str, path: &Path) -> io::Result<Value> {
    serde_yaml::from_str(input).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Failed to read {}: {error}", path.display()),
        )
    })
}

fn load_file(path: &Path, default_path: &Path) -> io::Result<Value> {
    let default_text = fs::read_to_string(default_path)?;
    let defaults = parse(&default_text, default_path)?;
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            eprintln!(
                "Warning: config.yaml not found at {}. Creating a new one with default values.",
                path.display()
            );
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(path, default_text)?;
            return Ok(defaults);
        }
        Err(error) => return Err(error),
    };
    // A mounted config may be read-only or shared with another release. Fill
    // missing defaults in memory, preserving comments and unknown keys on disk.
    let mut config = parse(&text, path)?;
    if config.is_null() {
        config = Value::Mapping(Mapping::new());
    }
    migrate_config(&mut config);
    merge_defaults(&mut config, &defaults);
    Ok(config)
}

fn merge_defaults(config: &mut Value, defaults: &Value) {
    if let (Value::Mapping(config), Value::Mapping(defaults)) = (config, defaults) {
        for (key, default) in defaults {
            if let Some(existing) = config.get_mut(key) {
                merge_defaults(existing, default);
            } else {
                config.insert(key.clone(), default.clone());
            }
        }
    }
}
