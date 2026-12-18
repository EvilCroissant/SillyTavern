mod access_log;
mod accounts;
mod admission;
mod assets_api;
mod avatars;
mod backgrounds;
mod browser_launch;
mod byaf;
mod card_archive;
mod catalog;
mod character_import;
mod characters;
mod charx;
mod chat_backups;
mod chat_completion;
mod chat_import;
mod chats;
mod cli;
mod cloud_discovery;
mod cloud_generation;
mod cloud_images;
mod cloud_images_extended;
mod cloud_speech;
mod content_manager;
mod cors;
mod cors_proxy;
mod custom_images;
mod data_maid;
mod extensions;
mod files;
mod fish_audio;
mod generation;
mod healthcheck;
mod horde_api;
mod https;
mod image_metadata;
mod images;
mod js_locale;
mod kobold;
mod legacy_routes;
mod local_caption;
mod local_classify;
mod local_speech;
mod model_compat;
mod model_http;
mod model_metadata;
mod multimodal_models;
mod network;
mod novelai_api;
mod openai_media;
mod openai_transcription;
mod openai_video;
mod plugin_host;
mod provider_request;
mod sd_api;
mod search_api;
mod secrets;
mod settings_snapshots;
mod speech_providers;
mod sprites_api;
mod startup_config;
mod startup_report;
mod stats;
mod storage;
mod text_models;
mod thumbnails;
mod tokenizers;
mod translate;
mod uploads;
mod vectors;
mod worldinfo;

use std::{
    io::{self, Write},
    ops::Deref,
    path::PathBuf,
    sync::{Arc, Weak},
    time::Instant,
};

use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, OriginalUri, Path, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{Next, from_fn, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use cli::Args;
use serde_json::{Value, json};
use tower::{ServiceExt, service_fn};
use tower_http::{
    compression::CompressionLayer,
    decompression::RequestDecompressionLayer,
    services::{ServeDir, ServeFile},
};

struct App {
    server: Arc<Server>,
    user_data: Arc<accounts::UserData>,
}

impl App {
    fn downgrade(&self) -> WeakApp {
        WeakApp(
            Arc::downgrade(&self.server),
            Arc::downgrade(&self.user_data),
        )
    }
}

struct WeakApp(Weak<Server>, Weak<accounts::UserData>);

impl WeakApp {
    fn upgrade(&self) -> Option<App> {
        Some(App {
            server: self.0.upgrade()?,
            user_data: self.1.upgrade()?,
        })
    }
}

impl Deref for App {
    type Target = Server;

    fn deref(&self) -> &Self::Target {
        &self.server
    }
}

struct Server {
    root: PathBuf,
    data_root: PathBuf,
    version: Value,
    config: serde_yaml::Value,
    cors: Option<cors::Cors>,
    cors_proxy_enabled: bool,
    admission: admission::Admission,
    access_log: Option<access_log::AccessLog>,
    accounts: accounts::Accounts,
    extensions: extensions::ExtensionState,
    cookie_name: String,
    cookie_secret: Vec<u8>,
    secure_cookies: bool,
    csrf_disabled: bool,
    model_http: model_http::ModelHttp,
    tokenizers: tokenizers::Models,
    bing: translate::Bing,
    plugin_host: Option<plugin_host::Forwarder>,
}

type AppState = Arc<App>;
type ApiResult<T> = Result<T, ApiError>;

struct ApiError(StatusCode, &'static str);

impl ApiError {
    fn bad(message: &'static str) -> Self {
        Self(StatusCode::BAD_REQUEST, message)
    }

    fn missing() -> Self {
        Self(StatusCode::NOT_FOUND, "Not found")
    }

    fn internal(error: impl std::fmt::Display) -> Self {
        eprintln!("{error}");
        Self(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
    }
}

impl From<io::Error> for ApiError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound => Self::missing(),
            _ => Self::internal(error),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

fn app_router(state: AppState, bundle: PathBuf) -> Router {
    let private = Router::new()
        .route("/version", get(version))
        .route("/api/ping", post(accounts::ping))
        .merge(legacy_routes::routes())
        .merge(cors_proxy::routes())
        .merge(catalog::routes())
        .merge(settings_snapshots::routes())
        .merge(stats::routes())
        .merge(sprites_api::routes())
        .merge(assets_api::routes())
        .merge(search_api::routes())
        .merge(sd_api::routes())
        .merge(custom_images::routes())
        .merge(cloud_discovery::routes())
        .merge(cloud_generation::routes())
        .merge(cloud_images::routes())
        .merge(cloud_images_extended::routes())
        .merge(cloud_speech::routes())
        .merge(model_metadata::routes())
        .merge(multimodal_models::routes())
        .merge(openai_media::routes())
        .merge(openai_transcription::routes())
        .merge(openai_video::routes())
        .merge(speech_providers::routes())
        .merge(fish_audio::routes())
        .merge(provider_request::routes())
        .merge(novelai_api::routes())
        .merge(horde_api::routes())
        .merge(content_manager::routes())
        .merge(data_maid::routes())
        .merge(chats::routes())
        .merge(chat_backups::routes())
        .merge(chat_import::routes())
        .merge(characters::routes())
        .merge(character_import::routes())
        .merge(backgrounds::routes())
        .merge(image_metadata::routes())
        .merge(files::routes())
        .merge(images::routes())
        .merge(avatars::routes())
        .merge(extensions::routes(state.clone()))
        .merge(chat_completion::routes())
        .merge(local_caption::routes())
        .merge(local_classify::routes())
        .merge(local_speech::routes())
        .merge(text_models::routes())
        .merge(kobold::routes())
        .merge(secrets::routes())
        .merge(tokenizers::routes())
        .merge(translate::routes())
        .merge(vectors::routes())
        .merge(thumbnails::routes())
        .merge(worldinfo::routes())
        .merge(accounts::private_routes())
        .merge(plugin_host::routes())
        .route("/api/{*path}", any(api_not_found))
        .method_not_allowed_fallback(api_not_found)
        .layer(from_fn(accounts::require_login));
    let error_page = state.data_root.join("_errors/url-not-found.html");
    Router::new()
        .route("/csrf-token", get(csrf_token))
        .route("/", get(accounts::home))
        .route("/login", get(accounts::login_page))
        .route(
            "/callback",
            get(|uri: OriginalUri| async { callback(None, uri) }),
        )
        .route(
            "/callback/{source}",
            get(|Path(source): Path<String>, uri: OriginalUri| async {
                callback(Some(source), uri)
            }),
        )
        .merge(private)
        .merge(accounts::public_routes())
        .route("/css/user.css", get(catalog::user_css))
        .route("/scripts/extensions/{*path}", any(extensions::asset))
        .route_service("/lib.js", ServeFile::new(bundle))
        .fallback_service(
            ServeDir::new(state.root.join("public"))
                .fallback(service_fn(move |request: Request| {
                    let error_page = error_page.clone();
                    async move {
                        if request.extensions().get::<accounts::Identity>().is_none() {
                            return Ok(accounts::forbidden());
                        }
                        let mut response = ServeFile::new(error_page)
                            .oneshot(request)
                            .await?
                            .into_response();
                        *response.status_mut() = StatusCode::NOT_FOUND;
                        Ok(response)
                    }
                }))
                .call_fallback_on_method_not_allowed(true),
        )
        .layer(from_fn_with_state(state.clone(), uploads::middleware))
        .layer(DefaultBodyLimit::disable())
        .layer(RequestDecompressionLayer::new())
        .layer(CompressionLayer::new().gzip(true))
        .layer(from_fn_with_state(state.clone(), csrf_guard))
        .layer(from_fn_with_state(state.clone(), accounts::identity))
        .layer(from_fn_with_state(state.clone(), admission::middleware))
        .layer(from_fn_with_state(state.clone(), cors::middleware))
        .layer(from_fn(response_headers))
        .with_state(state)
}

async fn api_not_found(State(app): State<AppState>) -> Response {
    let path = app.data_root.join("_errors/url-not-found.html");
    let body = tokio::fs::read(path).await.unwrap_or_default();
    (
        StatusCode::NOT_FOUND,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        body,
    )
        .into_response()
}

async fn response_headers(request: Request, next: Next) -> Response {
    let started = Instant::now();
    let mut response = next.run(request).await;
    let status = response.status();
    let raw_host_rejection = response
        .extensions()
        .get::<admission::RawHostRejection>()
        .is_some();
    let binary_preview = response
        .extensions()
        .get::<data_maid::BinaryPreview>()
        .is_some();
    if response.status() == StatusCode::NOT_FOUND
        && response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/html"))
    {
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
        );
    }
    let headers = response.headers_mut();
    let static_file = status.is_success() && headers.contains_key(header::ACCEPT_RANGES);
    if static_file {
        headers
            .entry(header::CACHE_CONTROL)
            .or_insert(HeaderValue::from_static("public, max-age=0"));
    }
    for (name, value) in [
        ("cross-origin-opener-policy", "same-origin"),
        ("cross-origin-resource-policy", "same-origin"),
        ("origin-agent-cluster", "?1"),
        ("referrer-policy", "no-referrer"),
        (
            "strict-transport-security",
            "max-age=31536000; includeSubDomains",
        ),
        ("x-content-type-options", "nosniff"),
        ("x-dns-prefetch-control", "off"),
        ("x-download-options", "noopen"),
        ("x-frame-options", "SAMEORIGIN"),
        ("x-permitted-cross-domain-policies", "none"),
        ("x-xss-protection", "0"),
    ] {
        headers.insert(
            name.parse::<header::HeaderName>()
                .expect("valid response header name"),
            HeaderValue::from_static(value),
        );
    }
    headers.insert(
        "x-response-time",
        HeaderValue::from_str(&format!(
            "{:.3}ms",
            started.elapsed().as_secs_f64() * 1000.0
        ))
        .expect("response time is a valid header value"),
    );
    if let Some(content_type) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !raw_host_rejection && !binary_preview && !value.contains("charset="))
    {
        let media_type = match content_type.split(';').next() {
            Some("text/javascript") if static_file => "application/javascript",
            Some(media_type) => media_type,
            None => "",
        };
        if media_type.starts_with("text/")
            || matches!(media_type, "application/json" | "application/javascript")
        {
            let charset = if static_file { "UTF-8" } else { "utf-8" };
            if let Ok(value) = format!("{media_type}; charset={charset}").parse() {
                headers.insert(header::CONTENT_TYPE, value);
            }
        }
    }
    response
}

fn callback(source: Option<String>, OriginalUri(uri): OriginalUri) -> Response {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    if let Some(source) = source {
        query.append_pair("source", &source);
    }
    if let Some(original) = uri.query().filter(|value| !value.is_empty()) {
        query.append_pair("query", original);
    }
    (
        StatusCode::TEMPORARY_REDIRECT,
        [(header::LOCATION, format!("/?{}", query.finish()))],
    )
        .into_response()
}

fn session(headers: &HeaderMap, app: &App) -> Option<Value> {
    let cookies = headers.get(header::COOKIE)?.to_str().ok()?;
    let get = |key: &str| {
        cookies.split(';').find_map(|cookie| {
            let (name, value) = cookie.trim().split_once('=')?;
            (name == key).then_some(value.trim_matches('"'))
        })
    };
    let cookie_value = get(&app.cookie_name)?;
    let signature = get(&format!("{}.sig", app.cookie_name))?;
    let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
    let signed = format!("{}={cookie_value}", app.cookie_name);
    let key = ring::hmac::Key::new(
        ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
        &app.cookie_secret,
    );
    ring::hmac::verify(&key, signed.as_bytes(), &signature).ok()?;
    let session = STANDARD.decode(cookie_value).ok()?;
    serde_json::from_slice::<Value>(&session)
        .ok()
        .filter(Value::is_object)
}

fn session_cookie(app: &App, session: &Value) -> ApiResult<(HeaderValue, HeaderValue)> {
    let encoded = if session.is_null() {
        String::new()
    } else {
        STANDARD.encode(serde_json::to_vec(session).map_err(ApiError::internal)?)
    };
    let signed = format!("{}={encoded}", app.cookie_name);
    let key = ring::hmac::Key::new(
        ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY,
        &app.cookie_secret,
    );
    let signature = URL_SAFE_NO_PAD.encode(ring::hmac::sign(&key, signed.as_bytes()).as_ref());
    let mut options = "; path=/".to_owned();
    let timeout = catalog::config_number(&app.config, "sessionTimeout", -1.0);
    if session.is_null() {
        options.push_str("; expires=Thu, 01 Jan 1970 00:00:00 GMT");
    } else if timeout != 0.0 {
        let seconds = if timeout < 0.0 { 34_560_000.0 } else { timeout };
        let expires = chrono::TimeDelta::try_milliseconds((seconds * 1000.0) as i64)
            .and_then(|duration| chrono::Utc::now().checked_add_signed(duration));
        if let Some(expires) = expires {
            options.push_str(&format!(
                "; expires={}",
                expires.format("%a, %d %b %Y %H:%M:%S GMT")
            ));
        }
    }
    options.push_str("; samesite=lax");
    if app.secure_cookies {
        options.push_str("; secure");
    }
    options.push_str("; httponly");
    let value = format!("{}={encoded}{options}", app.cookie_name);
    let signature_value = format!("{}.sig={signature}{options}", app.cookie_name);
    Ok((
        value.parse().map_err(ApiError::internal)?,
        signature_value.parse().map_err(ApiError::internal)?,
    ))
}

fn random_csrf_token() -> Result<String, ApiError> {
    let mut bytes = [0; 32];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
        .map_err(|_| ApiError::internal("Could not generate CSRF token"))?;
    let mut token = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        write!(&mut token, "{byte:02x}").expect("writing to a string cannot fail");
    }
    Ok(token)
}

async fn csrf_guard(State(app): State<AppState>, request: Request, next: Next) -> Response {
    if !app.csrf_disabled
        && !matches!(
            *request.method(),
            Method::GET | Method::HEAD | Method::OPTIONS
        )
    {
        let token = request
            .headers()
            .get("x-csrf-token")
            .and_then(|value| value.to_str().ok());
        let stored = request
            .extensions()
            .get::<accounts::Session>()
            .and_then(|session| {
                let value = session.read();
                value
                    .get("csrfToken")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        if token.is_none() || token != stored.as_deref() {
            return model_compat::status(StatusCode::FORBIDDEN);
        }
    }
    next.run(request).await
}

async fn csrf_token(
    State(app): State<AppState>,
    Extension(session): Extension<accounts::Session>,
) -> ApiResult<Json<Value>> {
    if app.csrf_disabled {
        return Ok(Json(json!({ "token": "disabled" })));
    }
    let mut session = session.read();
    if let Some(token) = session["csrfToken"].as_str() {
        return Ok(Json(json!({ "token": token })));
    }
    let token = random_csrf_token()?;
    session["csrfToken"] = json!(token);
    Ok(Json(json!({ "token": token })))
}

async fn version(State(app): State<AppState>) -> Json<Value> {
    Json(app.version.clone())
}

const USER_AGENT: &str = concat!("SillyTavern/", env!("CARGO_PKG_VERSION"));

fn package_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

fn version_info(root: &std::path::Path) -> Value {
    let version = package_version();
    let git = |args: &[&str]| -> Option<String> {
        let output = std::process::Command::new("git")
            .current_dir(root)
            .args(args)
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let revision = git(&["rev-parse", "--short", "HEAD"]);
    let branch = revision
        .as_ref()
        .and_then(|_| git(&["rev-parse", "--abbrev-ref", "HEAD"]));
    let date = branch
        .as_ref()
        .and_then(|_| git(&["show", "-s", "--format=%ci", "HEAD"]));
    let is_latest = date
        .as_ref()
        .and_then(|_| git(&["rev-parse", "HEAD", "@{u}"]))
        .is_none_or(|output| {
            let mut hashes = output.lines();
            hashes.next() == hashes.next()
        });
    json!({
        "agent": format!("SillyTavern:{version}:Cohee#1207"),
        "pkgVersion": version,
        "gitRevision": revision,
        "gitBranch": branch,
        "commitDate": date,
        "isLatest": is_latest,
    })
}

fn server_root() -> io::Result<PathBuf> {
    // Git and JavaScript file URLs expect ordinary Windows paths where possible.
    let executable = dunce::canonicalize(std::env::current_exe()?)?;
    let has_assets = |path: &&std::path::Path| {
        path.join("default/config.yaml").is_file() && path.join("public/index.html").is_file()
    };
    if let Some(root) = executable.ancestors().skip(1).find(has_assets) {
        return Ok(root.to_path_buf());
    }
    let cwd = std::env::current_dir()?;
    cwd.ancestors()
        .find(has_assets)
        .map(std::path::Path::to_path_buf)
        .ok_or_else(|| io::Error::other("Could not locate SillyTavern's public and default assets"))
}

fn frontend_bundle(root: &std::path::Path, bundle: Option<PathBuf>) -> io::Result<PathBuf> {
    if let Some(bundle) = bundle {
        if bundle.is_file() {
            return bundle.canonicalize();
        }
        return Err(io::Error::other("--bundle must point to a compiled lib.js"));
    }

    let path = root.join("rust/vendor/frontend/lib.js");
    if !path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Missing frontend bundle: {}", path.display()),
        ));
    }
    Ok(path)
}

fn cookie_secret(data_root: &std::path::Path) -> io::Result<Vec<u8>> {
    let file = storage::safe_path(data_root, &["cookie-secret.txt"])?;
    match std::fs::read(&file) {
        Ok(secret) if !secret.is_empty() => return Ok(secret),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut random = [0; 64];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut random)
        .map_err(|_| io::Error::other("Could not generate session secret"))?;
    let secret = STANDARD.encode(random).into_bytes();
    storage::atomic_write(&file, |writer| writer.write_all(&secret))?;
    Ok(secret)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    use clap::Parser;
    let mut args = Args::parse();
    if args.healthcheck {
        healthcheck::run(&args)?;
        return Ok(());
    }
    match args.command.take() {
        Some(cli::Command::Init) => {
            let (_, data_root, _) = startup_config::load(&server_root()?, &args)?;
            std::fs::create_dir_all(data_root)?;
            Ok(())
        }
        Some(cli::Command::Plugins { arguments }) => {
            plugin_host::command(&server_root()?, arguments.into_iter())?;
            Ok(())
        }
        Some(cli::Command::Recover { handle }) => {
            let (_, data_root, _) = startup_config::load(&server_root()?, &args)?;
            eprintln!("Enter the new password on stdin. An empty line clears it.");
            let mut password = String::new();
            if io::stdin().read_line(&mut password)? == 0 {
                return Err("No password provided on stdin".into());
            }
            accounts::recover(&data_root, &handle, password.trim_end_matches(['\r', '\n']))?;
            println!("Recovered account {handle}");
            Ok(())
        }
        None => serve(args),
    }
}

#[tokio::main]
async fn serve(mut args: Args) -> Result<(), Box<dyn std::error::Error>> {
    let root = server_root()?;
    let bundle = frontend_bundle(&root, args.bundle.take())?;
    let (config, data_root, config_path) = startup_config::load(&root, &args)?;

    let listen = args
        .listen
        .unwrap_or_else(|| catalog::config_bool(&config, "listen", false));
    let network_exposed = listen || args.host.is_some_and(|host| !host.is_loopback());
    let whitelist = args
        .whitelist
        .unwrap_or_else(|| catalog::config_bool(&config, "whitelistMode", true));
    let basic_auth = args
        .basic_auth_mode
        .unwrap_or_else(|| catalog::config_bool(&config, "basicAuthMode", false));
    let tls = if args
        .ssl
        .unwrap_or_else(|| catalog::config_bool(&config, "ssl.enabled", false))
    {
        let cert = args
            .cert_path
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                catalog::config_text(&config, "ssl.certPath")
                    .map_or_else(|| PathBuf::from("certs/cert.pem"), PathBuf::from)
            });
        let key = args
            .key_path
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                catalog::config_text(&config, "ssl.keyPath")
                    .map_or_else(|| PathBuf::from("certs/privkey.pem"), PathBuf::from)
            });
        if let Some(message) = https::path_diagnostic(&root, &cert, &key) {
            eprintln!("{}", startup_report::red(message));
            std::process::exit(1);
        }
        let passphrase = args
            .key_passphrase
            .clone()
            .or_else(|| catalog::config_text(&config, "ssl.keyPassphrase"))
            .unwrap_or_default();
        Some(https::server_context(
            &root.join(cert),
            &root.join(key),
            &passphrase,
        )?)
    } else {
        None
    };
    let requested_port = match args.port {
        Some(port) => port,
        None => {
            let value = catalog::config_number(&config, "port", 8000.0);
            if value.fract() != 0.0 || !(0.0..=65535.0).contains(&value) {
                return Err("Invalid port in server configuration".into());
            }
            value as u16
        }
    };
    std::fs::create_dir_all(&data_root)?;
    let data_root = data_root.canonicalize()?;
    let accounts = accounts::Accounts::open(&config, &root, &data_root, basic_auth)?;
    let errors = storage::safe_path(&data_root, &["_errors"])?;
    let admission = admission::Admission::from_config(
        &root,
        &config,
        &errors,
        network_exposed,
        whitelist,
        basic_auth,
        accounts.allow_listening(),
    )
    .await?;
    std::fs::create_dir_all(&errors)?;
    for name in [
        "url-not-found.html",
        "unauthorized.html",
        "forbidden-by-whitelist.html",
        "host-not-allowed.html",
    ] {
        let target = storage::safe_path(&errors, &[name])?;
        if !target.is_file() {
            std::fs::copy(root.join("default/content/errors").join(name), target)?;
        }
    }
    let access_log = access_log::AccessLog::open(&data_root, &config, listen);
    let listeners = network::bind(&args, &config, listen, requested_port).unwrap_or_else(|error| {
        eprintln!("{error}");
        std::process::exit(1);
    });
    let port = listeners.sockets[0].local_addr()?.port();
    let heartbeat_seconds = args
        .heartbeat_interval
        .unwrap_or_else(|| catalog::config_number(&config, "heartbeatInterval", 0.0));
    let cookie_secret = cookie_secret(&data_root)?;
    let hostname = std::process::Command::new("hostname")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .unwrap_or_else(|| "localhost".to_owned());
    let cookie_name = format!("session-{}", &storage::sha256_hex(hostname.as_bytes())[..8]);
    let csrf_disabled = args
        .disable_csrf
        .unwrap_or_else(|| catalog::config_bool(&config, "disableCsrfProtection", false));
    let cors_proxy_enabled = args
        .cors_proxy
        .unwrap_or_else(|| catalog::config_bool(&config, "enableCorsProxy", false));

    let default_data = accounts.default_data.clone();
    let server = Arc::new(Server {
        model_http: model_http::ModelHttp::new(&config, &args)?,
        extensions: extensions::ExtensionState::from_config(&config),
        version: version_info(&root),
        csrf_disabled,
        cors: cors::Cors::from_config(&config),
        cors_proxy_enabled,
        admission,
        access_log,
        config,
        accounts,
        cookie_name,
        cookie_secret,
        secure_cookies: tls.is_some(),
        root,
        data_root,
        tokenizers: tokenizers::Models::default(),
        bing: translate::Bing::default(),
        plugin_host: None,
    });
    let mut state = App {
        user_data: default_data,
        server,
    };
    for user_data in state.accounts.profile_data() {
        let app = App {
            user_data,
            server: state.server.clone(),
        };
        stats::initialize(&app.user_data);
        if let Err(error) = settings_snapshots::make(&app, true) {
            eprintln!("Could not back up settings: {}", error.1);
        }
    }
    let mut plugin_process = match plugin_host::Host::start(
        &state,
        &config_path,
        json!({
            "listen": listen,
            "port": port,
            "ssl": tls.is_some(),
            "disableCsrf": csrf_disabled,
            "enableCorsProxy": cors_proxy_enabled,
            "whitelistMode": whitelist,
            "basicAuthMode": basic_auth,
            "heartbeatInterval": heartbeat_seconds,
            "listenAddressIPv4": args.listen_address_ipv4.clone().or_else(|| catalog::config_text(&state.config, "listenAddress.ipv4")),
            "listenAddressIPv6": args.listen_address_ipv6.clone().or_else(|| catalog::config_text(&state.config, "listenAddress.ipv6")),
            "enableIPv4": listeners.ipv4,
            "enableIPv6": listeners.ipv6,
            "dnsPreferIPv6": args.dns_prefer_ipv6.unwrap_or_else(|| catalog::config_bool(&state.config, "dnsPreferIPv6", false)),
            "enableKeepAlive": args.enable_keep_alive.unwrap_or_else(|| catalog::config_bool(&state.config, "enableKeepAlive", false)),
            "browserLaunchEnabled": args.browser_launch_enabled.unwrap_or_else(|| catalog::config_bool(&state.config, "browserLaunch.enabled", false)),
            "browserLaunchHostname": args.browser_launch_hostname.clone().or_else(|| catalog::config_text(&state.config, "browserLaunch.hostname")),
            "browserLaunchPort": args.browser_launch_port.unwrap_or_else(|| catalog::config_number(&state.config, "browserLaunch.port", -1.0)),
            "browserLaunchAvoidLocalhost": args.browser_launch_avoid_localhost.unwrap_or_else(|| catalog::config_bool(&state.config, "browserLaunch.avoidLocalhost", false)),
            "requestProxyEnabled": args.request_proxy_enabled.unwrap_or_else(|| catalog::config_bool(&state.config, "requestProxy.enabled", false)),
            "requestProxyUrl": args.request_proxy_url.clone().or_else(|| catalog::config_text(&state.config, "requestProxy.url")),
            "requestProxyBypass": args.request_proxy_bypass.as_ref().map(|list|json!(list)).unwrap_or_else(|| catalog::config_json(&state.config, "requestProxy.bypass", json!([]))),
            "certPath": args.cert_path.as_deref().map(|s| s.to_string_lossy().into_owned()).or_else(|| catalog::config_text(&state.config, "ssl.certPath")),
            "keyPath": args.key_path.as_deref().map(|s| s.to_string_lossy().into_owned()).or_else(|| catalog::config_text(&state.config, "ssl.keyPath")),
            "keyPassphrase": args.key_passphrase.clone().or_else(|| catalog::config_text(&state.config, "ssl.keyPassphrase")),
        }),
    )
    .await
    {
        Ok(Some((process, forwarder))) => {
            Arc::get_mut(&mut state.server)
                .expect("server has no shared references")
                .plugin_host = Some(forwarder);
            Some(process)
        }
        Ok(None) => None,
        Err(error) => {
            eprintln!("Plugin loading failed: {error}");
            None
        }
    };
    let state = Arc::new(state);
    let browser_url =
        browser_launch::launch_url(&args, &state.config, &listeners, port, tls.is_some());
    if !args.desktop {
        browser_launch::launch(&args, &state.config, browser_url.as_ref());
    }
    let heartbeat = if heartbeat_seconds.is_finite() && heartbeat_seconds > 0.0 {
        let path = storage::safe_path(&state.data_root, &["heartbeat.json"])?;
        println!(
            "Heartbeat enabled. Updating {} every {heartbeat_seconds} seconds",
            startup_report::green(path.to_string_lossy())
        );
        network::heartbeat(path, heartbeat_seconds).await
    } else {
        None
    };
    let stats_saver = stats::start(&state);
    startup_report::listeners(
        &listeners.sockets,
        browser_url.as_ref(),
        port,
        tls.is_some(),
        listen,
        &state.data_root,
    );
    if let Some(process) = plugin_process.as_mut()
        && let Some(url) = browser_url.as_ref()
        && let Err(error) = process.started(url).await
    {
        eprintln!("Could not notify plugins that the server started: {error}");
    }
    let shutdown_plugins = async move {
        if let Some(process) = plugin_process
            && let Err(error) = process.stop().await
        {
            eprintln!("Plugin shutdown failed: {error}");
        }
    };
    let router = app_router(state.clone(), bundle);
    if args.desktop {
        let url = browser_url
            .as_ref()
            .ok_or_else(|| io::Error::other("Invalid desktop URL"))?;
        println!("SILLYTAVERN_READY={url}");
        io::stdout().flush()?;
    }
    let result = network::serve(
        listeners.sockets,
        router,
        tls,
        shutdown_plugins,
        args.desktop,
    )
    .await;
    stats_saver.abort();
    let _ = stats_saver.await;
    if let Some(heartbeat) = heartbeat {
        heartbeat.abort();
        let _ = heartbeat.await;
    }
    let _ = storage::blocking(move || {
        for user_data in state.accounts.profile_data() {
            stats::flush(&user_data);
            chat_backups::flush(&App {
                user_data,
                server: state.server.clone(),
            });
        }
        Ok(())
    })
    .await;
    result?;
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    if let Ok(mut sigterm) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = sigterm.recv() => {},
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}
