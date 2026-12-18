mod manager;

use std::{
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
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, Command},
    task::JoinHandle,
    time::timeout,
};

use crate::{
    App, AppState,
    accounts::{Identity, Session},
    catalog,
    network::ConnectionInfo,
};

pub use manager::command;

const TOKEN: &str = "x-sillytavern-plugin-host-token";
const PROFILE: &str = "x-sillytavern-plugin-host-profile";
const SECURE: &str = "x-sillytavern-plugin-host-secure";
const PEER: &str = "x-sillytavern-plugin-host-peer";
const SESSION: &str = "x-sillytavern-plugin-host-session";
const PRIVATE_PREFIX: &str = "x-sillytavern-plugin-host-";

#[derive(Clone)]
pub struct PluginSessionWritten;

pub struct Host {
    input: ChildStdin,
    exit: JoinHandle<io::Result<ExitStatus>>,
}

pub struct Forwarder {
    client: reqwest::Client,
    token: HeaderValue,
    port: u16,
    process: tokio::task::AbortHandle,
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
        let directory = app.root.join("plugins");
        if catalog::config_bool(&app.config, "enableServerPluginsAutoUpdate", true)
            && let Err(error) = manager::update(&directory).await
        {
            eprintln!("Plugin update failed: {error}");
        }
        let plugins = manager::discover(&directory)?;
        if plugins.is_empty() {
            return Ok(None);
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
        let mut init = json!({
            "plugins": plugins,
            "configPath": dunce::simplified(config_path),
            "dataRoot": dunce::simplified(&app.data_root),
            "commandLineArgs": args,
        });
        let mut random = [0; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut random)
            .map_err(|_| io::Error::other("Could not generate plugin token"))?;
        let secret = crate::storage::sha256_hex(&random);
        let mut token = HeaderValue::from_str(&secret).map_err(io::Error::other)?;
        token.set_sensitive(true);
        init["token"] = Value::String(secret);
        let runtime = app
            .root
            .join("node_modules/deno")
            .join(format!("deno{}", std::env::consts::EXE_SUFFIX));
        let cache = tempfile::Builder::new()
            .prefix("st-plugin-cache-")
            .tempdir()?;
        let mut child = Command::new(if runtime.is_file() {
            runtime
        } else {
            "deno".into()
        })
        .args([
            "run",
            "--allow-all",
            "--no-lock",
            "--node-modules-dir=manual",
            "--cached-only",
            "src/plugin-loader.js",
        ])
        .env("DENO_NO_UPDATE_CHECK", "1")
        .env("DENO_DIR", cache.path())
        .current_dir(&app.root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
        let mut input = child.stdin.take().expect("piped plugin stdin");
        let output = child.stdout.take().expect("piped plugin stdout");
        send(&mut input, &init).await?;
        let mut logs = BufReader::new(output).lines();
        let port = timeout(Duration::from_secs(60), async {
            while let Some(line) = logs.next_line().await? {
                if let Some(port) = line.strip_prefix("SILLYTAVERN_PLUGINS_READY=") {
                    return port.parse::<u16>().map_err(io::Error::other);
                }
                println!("{line}");
            }
            Err(io::Error::other(
                "Plugin loader exited before initialization",
            ))
        })
        .await??;
        tokio::spawn(async move {
            while let Ok(Some(line)) = logs.next_line().await {
                println!("{line}");
            }
        });
        let exit = tokio::spawn(async move {
            let _cache = cache;
            child.wait().await
        });
        let forwarder = Forwarder {
            client,
            token,
            port,
            process: exit.abort_handle(),
        };
        Ok(Some((Self { input, exit }, forwarder)))
    }

    pub async fn started(&mut self, url: &url::Url) -> io::Result<()> {
        send(
            &mut self.input,
            &json!({ "event": "server-started", "url": url.as_str() }),
        )
        .await
    }

    pub async fn stop(mut self) -> io::Result<()> {
        drop(self.input);
        let Ok(status) = timeout(Duration::from_secs(10), &mut self.exit).await else {
            self.exit.abort();
            let _ = self.exit.await;
            return Err(io::Error::other("Plugin loader timed out during shutdown"));
        };
        let status = status.map_err(io::Error::other)??;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "Plugin loader exited with {status}"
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
    let Some(host) = &app.plugin_host else {
        return crate::api_not_found(State(app)).await;
    };
    if host.process.is_finished() {
        return StatusCode::BAD_GATEWAY.into_response();
    }
    match host.forward(&app, request).await {
        Ok(response) => response,
        Err(error) => {
            eprintln!("Plugin request failed: {}", error.without_url());
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

impl Forwarder {
    async fn forward(&self, app: &App, request: Request) -> Result<Response, reqwest::Error> {
        let (mut parts, body) = request.into_parts();
        let path = parts
            .uri
            .path_and_query()
            .map_or("/", |value| value.as_str());
        let url = format!("http://127.0.0.1:{}{path}", self.port);
        strip_headers(&mut parts.headers);
        parts.headers.insert(TOKEN, self.token.clone());
        parts.headers.insert(
            SECURE,
            HeaderValue::from_static(if app.secure_cookies { "true" } else { "false" }),
        );
        if let Some(identity) = parts.extensions.get::<Identity>() {
            let profile = STANDARD.encode(identity.profile().to_string());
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
        let session = parts.extensions.get::<Session>();
        if let Some(session) = session {
            let encoded = STANDARD.encode(session.read().to_string());
            let mut value =
                HeaderValue::from_str(&encoded).expect("base64 is a valid header value");
            value.set_sensitive(true);
            parts.headers.insert(SESSION, value);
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
        if let Some(session) = session
            && let Some(encoded) = headers.get(SESSION)
            && let Ok(bytes) = STANDARD.decode(encoded.as_bytes())
            && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
            && (value.is_object() || value.is_null())
        {
            *session.read() = value;
        }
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
