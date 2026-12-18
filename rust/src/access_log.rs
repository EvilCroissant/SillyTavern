use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    sync::Mutex,
};

use axum::http::HeaderValue;
use chrono::{SecondsFormat, Utc};
use tokio::io::AsyncWriteExt;

use crate::{catalog, startup_report, storage};

pub struct AccessLog {
    path: PathBuf,
    known_clients: Mutex<HashSet<String>>,
    console: bool,
}

impl AccessLog {
    pub fn open(data_root: &Path, config: &serde_yaml::Value, listen: bool) -> Option<Self> {
        let path = data_root.join("access.log");
        (listen && catalog::config_bool(config, "logging.enableAccessLog", true)).then(|| Self {
            path,
            known_clients: Mutex::default(),
            console: catalog::config_number(config, "logging.minLogLevel", 0.0) <= 1.0,
        })
    }

    pub async fn record(&self, client: String, user_agent: Option<&HeaderValue>) {
        {
            let mut known = self
                .known_clients
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if !known.insert(client.clone()) {
                return;
            }
        }
        let agent = user_agent.map_or_else(
            || "undefined".to_owned(),
            |value| value.as_bytes().iter().copied().map(char::from).collect(),
        );
        if self.console {
            println!(
                "{}",
                startup_report::yellow(format!(
                    "New connection from {client}; User Agent: {agent}\n"
                ))
            );
        }
        let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let line = format!("{timestamp} {client} {agent}\n");
        if let Err(error) = self.append(&line).await {
            eprintln!("Failed to write access log: {error}");
        }
    }

    async fn append(&self, line: &str) -> io::Result<()> {
        let parent = self.path.parent().expect("log path has a data directory");
        let path = storage::safe_path(parent, &["access.log"])?;
        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .await?;
        file.write_all(line.as_bytes()).await?;
        file.flush().await
    }
}
