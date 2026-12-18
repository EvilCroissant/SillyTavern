use std::{
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

use crate::extensions::repository::{Backend, Repository};

#[tokio::main(flavor = "current_thread")]
pub async fn command(root: &Path, args: impl Iterator<Item = OsString>) -> io::Result<()> {
    let directory = root.join("plugins");
    let args = args.collect::<Vec<_>>();
    match args.as_slice() {
        [action, url] if action == "install" => {
            let url = url
                .to_str()
                .ok_or_else(|| io::Error::other("Invalid Git URL"))?;
            install(&directory, url).await
        }
        [action] if action == "update" => update(&directory).await,
        _ => Err(io::Error::other(
            "Usage: plugins install <git-url> | plugins update",
        )),
    }
}

pub(super) fn discover(directory: &Path) -> io::Result<Vec<Vec<PathBuf>>> {
    let entries = match directory.read_dir() {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut paths = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    paths.sort_unstable();
    let mut plugins = Vec::new();
    for path in paths {
        if path.is_dir() {
            let mut candidates = Vec::new();
            let manifest = path.join("package.json");
            if manifest.is_file() {
                match fs::read(&manifest).and_then(|bytes| {
                    serde_json::from_slice::<serde_json::Value>(&bytes).map_err(io::Error::other)
                }) {
                    Ok(package) => {
                        if let Some(main) = package["main"].as_str() {
                            candidates.push(path.join(main));
                        }
                    }
                    Err(error) => eprintln!("Failed to load {}: {error}", manifest.display()),
                }
            }
            for name in ["index.js", "index.cjs", "index.mjs"] {
                let entry = path.join(name);
                if entry.is_file() && !candidates.contains(&entry) {
                    candidates.push(entry);
                }
            }
            if !candidates.is_empty() {
                plugins.push(candidates);
            }
        } else if matches!(
            path.extension().and_then(|ext| ext.to_str()),
            Some("js" | "cjs" | "mjs")
        ) {
            plugins.push(vec![path]);
        }
    }
    Ok(plugins)
}

async fn install(directory: &Path, url: &str) -> io::Result<()> {
    let name = url
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\', ':'])
        .next()
        .unwrap_or_default();
    let id = name.strip_suffix(".git").unwrap_or(name);
    if matches!(id, "" | "." | "..") {
        return Err(io::Error::other("Invalid plugin repository name"));
    }
    fs::create_dir_all(directory)?;
    let destination = directory.join(id);
    if destination.try_exists()? {
        return Err(io::Error::other(format!(
            "Plugin directory already exists: {id}"
        )));
    }
    let backend = Backend::parse(env::var("SILLYTAVERN_GIT_BACKEND").ok().as_deref());
    // A partial checkout must never become a discoverable plugin.
    let staging = tempfile::tempdir_in(directory)?;
    backend.clone(url, staging.path(), None).await?;
    fs::rename(staging.path(), destination)?;
    println!("Installed server plugin {id}");
    Ok(())
}

pub(super) async fn update(directory: &Path) -> io::Result<()> {
    if !directory.is_dir() {
        return Ok(());
    }
    let mut failures = 0;
    for entry in directory.read_dir()? {
        let entry = entry?;
        let id = entry.file_name();
        let id = id.to_string_lossy();
        if id.starts_with('.') || !entry.path().join(".git").exists() {
            continue;
        }
        match Repository::new(entry.path()).fast_forward().await {
            Ok(commit) => println!("Server plugin {id} at {commit}"),
            Err(error) => {
                failures += 1;
                eprintln!("Could not update plugin {id}: {error}");
            }
        }
    }
    if failures != 0 {
        return Err(io::Error::other(format!(
            "{failures} plugin updates failed"
        )));
    }
    Ok(())
}
