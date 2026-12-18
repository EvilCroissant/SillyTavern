use std::{
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::Stdio,
};

use tokio::process::Command;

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
        [action] if action == "update" => update(&discover(&directory)?).await,
        _ => Err(io::Error::other(
            "Usage: plugins install <git-url> | plugins update",
        )),
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_'))
}

fn binary(directory: &Path) -> PathBuf {
    directory.join(format!("plugin{}", env::consts::EXE_SUFFIX))
}

pub(super) fn executable(directory: &Path) -> PathBuf {
    let prebuilt = binary(directory);
    if prebuilt.is_file() {
        prebuilt
    } else {
        binary(&directory.join("target/release"))
    }
}

pub(super) fn discover(directory: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let entries = match directory.read_dir() {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut plugins = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(id) = entry.file_name().into_string() else {
            continue;
        };
        let path = entry.path();
        if valid_id(&id) && (executable(&path).is_file() || path.join("Cargo.toml").is_file()) {
            plugins.push((id, path));
        }
    }
    plugins.sort_unstable();
    Ok(plugins)
}

async fn install(directory: &Path, url: &str) -> io::Result<()> {
    let name = url
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\', ':'])
        .next()
        .unwrap_or_default();
    let id = name
        .strip_suffix(".git")
        .unwrap_or(name)
        .to_ascii_lowercase();
    if !valid_id(&id) {
        return Err(io::Error::other(
            "Plugin repository names must use letters, digits, _ or -",
        ));
    }
    fs::create_dir_all(directory)?;
    let destination = directory.join(&id);
    if destination.try_exists()? {
        return Err(io::Error::other(format!(
            "Plugin directory already exists: {id}"
        )));
    }
    let backend = Backend::parse(env::var("SILLYTAVERN_GIT_BACKEND").ok().as_deref());
    // A partial checkout or failed build must never become a discoverable plugin.
    let staging = tempfile::tempdir_in(directory)?;
    backend.clone(url, staging.path(), None).await?;
    prepare(staging.path()).await?;
    fs::rename(staging.path(), destination)?;
    println!("Installed server plugin {id}");
    Ok(())
}

async fn prepare(directory: &Path) -> io::Result<()> {
    if !binary(directory).is_file() && directory.join("Cargo.toml").is_file() {
        let status = Command::new("cargo")
            .args([
                "build",
                "--release",
                "--bin",
                "plugin",
                "--target-dir",
                "target",
            ])
            .current_dir(directory)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .status()
            .await?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "Plugin build exited with {status}"
            )));
        }
    }
    let entry = executable(directory);
    if !entry.is_file() {
        return Err(io::Error::other(
            "Missing plugin executable or Cargo binary target 'plugin'",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if entry.metadata()?.permissions().mode() & 0o111 == 0 {
            return Err(io::Error::other("Plugin binary has no execute permission"));
        }
    }
    Ok(())
}

pub(super) async fn update(plugins: &[(String, PathBuf)]) -> io::Result<()> {
    let mut failures = 0;
    for (id, directory) in plugins {
        if !directory.join(".git").exists() {
            continue;
        }
        match update_one(directory).await {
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

async fn update_one(directory: &Path) -> io::Result<String> {
    let repo = Repository::new(directory.to_owned());
    let commit = repo.fast_forward().await?;
    let marker = directory.join("target/.plugin-commit");
    if !executable(directory).is_file()
        || fs::read_to_string(&marker).ok().as_ref() != Some(&commit)
    {
        prepare(directory).await?;
        if !binary(directory).is_file() {
            fs::write(marker, &commit)?;
        }
    }
    Ok(commit)
}
