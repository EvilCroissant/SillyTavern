use std::{
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};

use regex::Regex;
use serde::Serialize;
use tokio::{process::Command, time::timeout};

#[derive(Clone, Copy)]
pub enum Backend {
    Auto,
    System,
    Builtin,
}

impl Backend {
    pub fn parse(value: Option<&str>) -> Self {
        match value.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("system") => Self::System,
            Some("builtin") => Self::Builtin,
            _ => Self::Auto,
        }
    }

    pub async fn clone(
        self,
        url: &str,
        destination: &Path,
        branch: Option<&str>,
    ) -> io::Result<()> {
        let builtin = match self {
            Self::Builtin => true,
            Self::Auto => matches!(git(None, ["--version"]).await,
                Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied)),
            Self::System => false,
        };
        if builtin {
            let (url, destination, branch) = (
                url.to_owned(),
                destination.to_owned(),
                branch.map(str::to_owned),
            );
            return tokio::task::spawn_blocking(move || {
                let mut options = git2::FetchOptions::new();
                options.depth(1);
                let mut builder = git2::build::RepoBuilder::new();
                builder.fetch_options(options);
                if let Some(branch) = &branch {
                    builder.branch(branch);
                }
                builder
                    .clone(&url, &destination)
                    .map(|_| ())
                    .map_err(io::Error::other)
            })
            .await
            .map_err(io::Error::other)?;
        }
        let mut args: Vec<&OsStr> = ["clone", "--depth", "1"]
            .into_iter()
            .map(OsStr::new)
            .collect();
        if let Some(branch) = branch {
            args.extend(["--branch", branch].into_iter().map(OsStr::new));
        }
        args.extend([OsStr::new("--"), OsStr::new(url), destination.as_os_str()]);
        git(None, args).await.map(|_| ())
    }
}

pub struct Repository(PathBuf);

#[derive(Serialize)]
pub struct Branch {
    pub current: bool,
    commit: String,
    pub name: String,
    label: String,
}

pub struct Status {
    pub branch: String,
    pub commit: String,
    pub is_up_to_date: bool,
    pub remote_url: String,
}

impl Repository {
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    async fn run(&self, args: &[&str]) -> io::Result<String> {
        git(Some(&self.0), args).await
    }

    pub async fn head(&self) -> io::Result<String> {
        let root = self.run(&["rev-parse", "--show-toplevel"]).await?;
        if tokio::fs::canonicalize(root).await? != tokio::fs::canonicalize(&self.0).await? {
            return Err(io::Error::other("Extension is not a Git working-tree root"));
        }
        self.run(&["rev-parse", "HEAD"]).await
    }

    pub async fn status(&self, commit: String) -> io::Result<Status> {
        self.run(&["fetch", "origin"]).await?;
        let branch = self
            .branches(false)
            .await?
            .into_iter()
            .find(|branch| branch.current)
            .map_or_else(String::new, |branch| branch.name);
        let range = format!("{commit}..refs/remotes/origin/{branch}");
        let changes = self
            .run(&["log", "-1", "--format=%H", &range, "--"])
            .await?;
        let remotes = self.run(&["remote"]).await?;
        let remote_url = match remotes.lines().next() {
            Some(remote) => self.run(&["remote", "get-url", "--", remote]).await?,
            None => String::new(),
        };
        Ok(Status {
            branch,
            commit,
            is_up_to_date: changes.is_empty(),
            remote_url,
        })
    }

    pub async fn pull(&self, branch: &str) -> io::Result<()> {
        self.run(&["pull", "--", "origin", branch]).await?;
        Ok(())
    }

    pub async fn fast_forward(&self) -> io::Result<String> {
        self.head().await?;
        self.run(&["pull", "--ff-only", "--no-rebase"]).await?;
        self.head().await
    }

    pub async fn refresh_all(&self) -> io::Result<()> {
        if self.run(&["rev-parse", "--is-shallow-repository"]).await? == "true" {
            self.run(&["fetch", "--unshallow", "origin"]).await?;
        }
        self.run(&["remote", "set-branches", "origin", "*"]).await?;
        self.run(&["fetch", "origin"]).await?;
        Ok(())
    }

    pub async fn branches(&self, remote: bool) -> io::Result<Vec<Branch>> {
        let output = if remote {
            self.run(&["branch", "-v", "-r", "--list", "origin/*"])
                .await?
        } else {
            self.run(&["branch", "-v"]).await?
        };
        static ENTRY: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^([*+]\s)?(\S+)\s+([a-z0-9]+)\s?(.*)$").expect("git branch pattern")
        });
        static DETACHED: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^([*+]\s)?\((?:HEAD )?detached (?:from|at) (\S+)\)\s+([a-z0-9]+)\s(.*)$")
                .expect("git detached branch pattern")
        });
        let mut branches: Vec<_> = output
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                let matched = DETACHED.captures(line).or_else(|| ENTRY.captures(line))?;
                Some(Branch {
                    current: matched
                        .get(1)
                        .is_some_and(|prefix| prefix.as_str().starts_with('*')),
                    name: matched[2].to_owned(),
                    commit: matched[3].to_owned(),
                    label: matched[4].to_owned(),
                })
            })
            .collect();
        // JavaScript enumerates integer object keys before other branch names.
        branches.sort_by_key(|branch| {
            branch
                .name
                .parse::<u32>()
                .ok()
                .filter(|id| id.to_string() == branch.name)
                .unwrap_or(u32::MAX)
        });
        Ok(branches)
    }

    pub async fn checkout(&self, branch: &str, remote: Option<&str>) -> io::Result<()> {
        if branch.starts_with('-') || branch.is_empty() {
            return Err(io::Error::other("Invalid Git branch"));
        }
        if let Some(remote) = remote {
            let source = format!("refs/remotes/{remote}");
            self.run(&["checkout", "-b", branch, &source, "--"]).await?;
        } else {
            self.run(&["checkout", branch, "--"]).await?;
        }
        Ok(())
    }
}

async fn git<I, A>(directory: Option<&Path>, args: I) -> io::Result<String>
where
    I: IntoIterator<Item = A>,
    A: AsRef<OsStr>,
{
    let mut process = Command::new("git");
    process
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .arg("-c")
        .arg("color.branch=false")
        .kill_on_drop(true);
    if let Some(directory) = directory {
        process.current_dir(directory);
    }
    let output = timeout(Duration::from_secs(300), process.args(args).output()).await??;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "Git exited with {}",
            output.status
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned())
}
