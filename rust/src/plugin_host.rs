mod manager;

use std::{
    collections::HashMap,
    io,
    path::Path,
    process::{ExitStatus, Stdio},
    time::Duration,
};

use axum::{
    Router,
    body::{Body, HttpBody},
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, Command},
    task::{AbortHandle, JoinHandle},
    time::timeout,
};

use crate::{App, AppState, accounts::Identity, catalog, network::ConnectionInfo};

pub use manager::command;

const TOKEN: &str = "x-sillytavern-plugin-host-token";
const PROFILE: &str = "x-sillytavern-plugin-host-profile";
const SECURE: &str = "x-sillytavern-plugin-host-secure";
const PEER: &str = "x-sillytavern-plugin-host-peer";
const SESSION_VERSION: &str = "x-sillytavern-plugin-host-session-version";
const PRIVATE_PREFIX: &str = "x-sillytavern-plugin-host-";

#[derive(Clone)]
pub struct PluginSessionWritten;

pub struct Host {
    processes: Vec<Plugin>,
}

struct Plugin {
    id: String,
    input: ChildStdin,
    exit: JoinHandle<io::Result<ExitStatus>>,
}

pub struct Forwarder {
    endpoints: HashMap<String, Endpoint>,
    client: reqwest::Client,
}

struct Endpoint {
    token: HeaderValue,
    port: u16,
    process: AbortHandle,
}

impl Host {
    pub async fn start(
        app: &App,
        config_path: &Path,
        args: Value,
    ) -> io::Result<Option<(Self, Forwarder)>> {
        if !catalog::config_bool(&app.config, "enableServerPlugins", false) {
            return Ok(None);
        }
        let plugins = manager::discover(&app.root.join("plugins"))?;
        if plugins.is_empty() {
            return Ok(None);
        }
        if catalog::config_bool(&app.config, "enableServerPluginsAutoUpdate", true)
            && let Err(error) = manager::update(&plugins).await
        {
            eprintln!("Plugin update failed: {error}");
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .http1_only()
            .pool_max_idle_per_host(0)
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .build()
            .map_err(io::Error::other)?;
        let mut endpoints = HashMap::new();
        let mut processes = Vec::new();
        for (id, directory) in plugins {
            let init = json!({
                "event": "init",
                "id": id,
                "mount": format!("/api/plugins/{id}"),
                "configPath": config_path,
                "dataRoot": app.data_root,
                "commandLineArgs": args,
            });
            match Plugin::start(&id, &directory, init).await {
                Ok((plugin, endpoint)) => {
                    println!("Loaded server plugin {id}");
                    endpoints.insert(id, endpoint);
                    processes.push(plugin);
                }
                Err(error) => eprintln!("Could not start plugin {id}: {error}"),
            }
        }
        Ok(Some((Self { processes }, Forwarder { endpoints, client })))
    }

    pub async fn started(&mut self, url: &url::Url) -> io::Result<()> {
        let message = json!({ "event": "server-started", "url": url.as_str() });
        let mut result = Ok(());
        for plugin in &mut self.processes {
            if let Err(error) = send(&mut plugin.input, &message).await {
                result = Err(io::Error::other(format!("{}: {error}", plugin.id)));
            }
        }
        result
    }

    pub async fn stop(self) -> io::Result<()> {
        join_all(self.processes.into_iter().map(Plugin::stop))
            .await
            .into_iter()
            .collect()
    }
}

impl Plugin {
    async fn start(id: &str, directory: &Path, mut init: Value) -> io::Result<(Self, Endpoint)> {
        let mut random = [0; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut random)
            .map_err(|_| io::Error::other("Could not generate plugin token"))?;
        let secret = crate::storage::sha256_hex(&random);
        let mut token = HeaderValue::from_str(&secret).map_err(io::Error::other)?;
        token.set_sensitive(true);
        init["token"] = Value::String(secret);
        let mut child = Command::new(manager::executable(directory))
            .current_dir(directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut input = child.stdin.take().expect("piped plugin stdin");
        let output = child.stdout.take().expect("piped plugin stdout");
        // stdout is reserved for the readiness record. Plugins log to stderr.
        let mut line = String::new();
        timeout(Duration::from_secs(10), async {
            send(&mut input, &init).await?;
            BufReader::new(output).take(1024).read_line(&mut line).await
        })
        .await??;
        if !line.ends_with('\n') {
            return Err(io::Error::other(
                "Missing or oversized plugin readiness record",
            ));
        }
        #[derive(serde::Deserialize)]
        struct Ready {
            port: std::num::NonZeroU16,
        }
        let ready: Ready = serde_json::from_str(&line).map_err(io::Error::other)?;
        let exit = tokio::spawn(async move { child.wait().await });
        let endpoint = Endpoint {
            token,
            port: ready.port.get(),
            process: exit.abort_handle(),
        };
        Ok((
            Self {
                id: id.to_owned(),
                input,
                exit,
            },
            endpoint,
        ))
    }

    async fn stop(mut self) -> io::Result<()> {
        drop(self.input);
        let Ok(status) = timeout(Duration::from_secs(3), &mut self.exit).await else {
            // Cancelling the waiter drops the kill_on_drop child.
            self.exit.abort();
            let _ = self.exit.await;
            return Err(io::Error::other(format!(
                "{} timed out during shutdown",
                self.id
            )));
        };
        let status = status.map_err(io::Error::other)??;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "{} exited with {status}",
                self.id
            )))
        }
    }
}

async fn send(input: &mut ChildStdin, value: &Value) -> io::Result<()> {
    let mut message = serde_json::to_vec(value).map_err(io::Error::other)?;
    message.push(b'\n');
    input.write_all(&message).await
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/plugins", any(forward))
        .route("/api/plugins/", any(forward))
        .route("/api/plugins/{*path}", any(forward))
}

async fn forward(State(app): State<AppState>, request: Request) -> Response {
    let id = request
        .uri()
        .path()
        .strip_prefix("/api/plugins/")
        .and_then(|tail| tail.split('/').next())
        .unwrap_or_default();
    let Some(host) = &app.plugin_host else {
        return crate::api_not_found(State(app)).await;
    };
    let Some(endpoint) = host.endpoints.get(id) else {
        return crate::api_not_found(State(app)).await;
    };
    if endpoint.process.is_finished() {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    match host.forward(&app, endpoint, request).await {
        Ok(response) => response,
        Err(error) => {
            eprintln!("Plugin request failed: {}", error.without_url());
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

impl Forwarder {
    async fn forward(
        &self,
        app: &App,
        endpoint: &Endpoint,
        request: Request,
    ) -> Result<Response, reqwest::Error> {
        let (mut parts, body) = request.into_parts();
        let path = parts
            .uri
            .path_and_query()
            .map_or("/", |value| value.as_str());
        let url = format!("http://127.0.0.1:{}{path}", endpoint.port);
        strip_headers(&mut parts.headers);
        parts.headers.insert(TOKEN, endpoint.token.clone());
        parts.headers.insert(
            SECURE,
            HeaderValue::from_static(if app.secure_cookies { "true" } else { "false" }),
        );
        if let Some(identity) = parts.extensions.get::<Identity>() {
            let user = identity.profile();
            let profile = STANDARD.encode(
                json!({
                    "handle": user["handle"], "name": user["name"], "admin": user["admin"],
                    "created": user["created"], "enabled": user["enabled"],
                })
                .to_string(),
            );
            let mut value =
                HeaderValue::from_str(&profile).expect("base64 is a valid header value");
            value.set_sensitive(true);
            parts.headers.insert(PROFILE, value);
        }
        if let Some(ConnectInfo(connection)) = parts.extensions.get::<ConnectInfo<ConnectionInfo>>()
        {
            let peer = connection.peer.to_string();
            parts.headers.insert(
                PEER,
                HeaderValue::from_str(&peer).expect("socket address is a valid header value"),
            );
        }
        if app.accounts.enabled
            && let Some(session) = parts.extensions.get::<crate::accounts::Session>()
            && let Some(version) = session.read()["version"].as_str()
            && let Ok(version) = HeaderValue::from_str(version)
        {
            parts.headers.insert(SESSION_VERSION, version);
        }

        let mut outgoing = self
            .client
            .request(parts.method, url)
            .headers(parts.headers);
        if !body.is_end_stream() {
            outgoing = outgoing.body(reqwest::Body::wrap_stream(body.into_data_stream()));
        }
        let mut incoming = outgoing.send().await?;
        let status = incoming.status();
        let mut headers = std::mem::take(incoming.headers_mut());
        strip_headers(&mut headers);
        let mut response = Response::new(Body::from_stream(incoming.bytes_stream()));
        *response.status_mut() = status;
        if headers.get_all(header::SET_COOKIE).iter().any(|cookie| {
            cookie
                .to_str()
                .ok()
                .and_then(|cookie| cookie.split_once('='))
                .is_some_and(|(name, _)| name == app.cookie_name)
        }) {
            response.extensions_mut().insert(PluginSessionWritten);
        }
        *response.headers_mut() = headers;
        Ok(response)
    }
}

fn strip_headers(headers: &mut HeaderMap) {
    let private: Vec<_> = headers
        .keys()
        .filter(|name| name.as_str().starts_with(PRIVATE_PREFIX))
        .cloned()
        .collect();
    for name in private {
        headers.remove(name);
    }
    let names: Vec<_> = headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| header::HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect();
    for name in names {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}
