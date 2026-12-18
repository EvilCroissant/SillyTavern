use std::{
    env, fs, io,
    path::{Path, PathBuf},
};

use serde_yaml::{Mapping, Value};

use crate::{Args, catalog, storage};

pub fn environment_value(key: &str) -> Option<String> {
    env::var(environment_key(key)).ok()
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
    let original = parse(&text, path)?;
    let mut config = if original.is_null() {
        Value::Mapping(Mapping::new())
    } else {
        original.clone()
    };
    let added = merge_defaults(&mut config, &defaults);
    if !added {
        return Ok(original);
    }
    let updated = fs::canonicalize(path).and_then(|target| {
        let permissions = fs::metadata(&target)?.permissions();
        storage::atomic_write(&target, |writer| {
            serde_yaml::to_writer(writer, &config).map_err(io::Error::other)
        })?;
        fs::set_permissions(target, permissions)
    });
    if let Err(error) = updated {
        eprintln!("Could not update config.yaml: {error}");
        return parse(&fs::read_to_string(path)?, path);
    }
    Ok(config)
}

fn has_leaf(value: &Value) -> bool {
    match value {
        Value::Mapping(map) => map.values().any(has_leaf),
        Value::Null => false,
        _ => true,
    }
}

fn merge_defaults(config: &mut Value, defaults: &Value) -> bool {
    match (config, defaults) {
        (Value::Mapping(config), Value::Mapping(defaults)) => {
            let mut added = false;
            for (key, default) in defaults {
                if let Some(existing) = config.get_mut(key) {
                    added |= merge_defaults(existing, default);
                } else {
                    added |= has_leaf(default);
                    config.insert(key.clone(), default.clone());
                }
            }
            added
        }
        _ => false,
    }
}
