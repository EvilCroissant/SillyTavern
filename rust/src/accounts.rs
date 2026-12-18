mod admin;
mod backup;
mod recovery;

use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use axum::{
    Extension, Json, RequestExt, Router,
    extract::{FromRequestParts, Request, State},
    http::{HeaderMap, Method, StatusCode, header, request::Parts},
    middleware::Next,
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use openssl::{hash, memcmp, pkcs5};
use serde_json::{Value, json};
use tower::ServiceExt;
use tower_http::services::ServeFile;
use unicode_normalization::UnicodeNormalization;

use crate::{
    ApiResult, App, AppState, admission, catalog, chat_backups, chats, settings_snapshots, stats,
    storage,
};

const DEFAULT_HANDLE: &str = "default-user";

pub struct Accounts {
    pub enabled: bool,
    pub default_data: Arc<UserData>,
    default_user: Value,
    data: Mutex<HashMap<String, Arc<UserData>>>,
    writes: Mutex<()>,
    discreet: bool,
    login_attempts: Limiter,
    recover: recovery::Recovery,
    reset: recovery::Recovery,
    allow_listening: bool,
    per_user_basic: bool,
    basic_auth_enabled: bool,
    authelia: bool,
    authentik: bool,
    trusted_proxies: admission::TrustedPeers,
}

pub struct UserData {
    pub handle: String,
    pub profile: PathBuf,
    pub writes: tokio::sync::Mutex<()>,
    pub settings_autosave: Mutex<settings_snapshots::Autosave>,
    pub chat_backups: Mutex<chat_backups::BackupQueue>,
    pub(crate) stats: Mutex<stats::Stats>,
    pub summaries: Mutex<crate::characters::SummaryCache>,
    pub previews: tokio::sync::Mutex<chats::PreviewCache>,
}

impl UserData {
    fn new(data_root: &Path, handle: &str) -> io::Result<Self> {
        Ok(Self {
            handle: handle.to_owned(),
            profile: storage::safe_path(data_root, &[handle])?,
            writes: tokio::sync::Mutex::default(),
            settings_autosave: Mutex::default(),
            chat_backups: Mutex::default(),
            stats: Mutex::default(),
            summaries: Mutex::default(),
            previews: tokio::sync::Mutex::default(),
        })
    }
}

impl Accounts {
    pub fn open(
        config: &serde_yaml::Value,
        root: &Path,
        data_root: &Path,
        basic_auth: bool,
    ) -> io::Result<Self> {
        let enabled = catalog::config_bool(config, "enableUserAccounts", false);
        let default_user = json!({
            "handle": DEFAULT_HANDLE, "name": "User", "created": now(),
            "password": "", "salt": "", "admin": true, "enabled": true,
        });
        fs::create_dir_all(storage::safe_path(data_root, &["_storage"])?)?;
        let mut users = list_users(data_root)?;
        if users.is_empty() {
            save_user(data_root, &default_user)?;
            users.push(default_user.clone());
        }
        let allow_listening = enabled
            && users.iter().all(|user| {
                !storage::truthy(&user["enabled"])
                    || !storage::truthy(&user["admin"])
                    || has_password(user)
            });
        let default_data = Arc::new(UserData::new(data_root, DEFAULT_HANDLE)?);
        let mut data = HashMap::new();
        for user in &users {
            let Some(handle) = user["handle"].as_str() else {
                continue;
            };
            let profile = if handle == DEFAULT_HANDLE {
                default_data.clone()
            } else {
                Arc::new(UserData::new(data_root, handle)?)
            };
            storage::create_profile_directories(&profile.profile)?;
            storage::initialize(root, &profile.profile)?;
            data.insert(handle.to_owned(), profile);
        }
        if !enabled && !data.contains_key(DEFAULT_HANDLE) {
            storage::create_profile_directories(&default_data.profile)?;
            storage::initialize(root, &default_data.profile)?;
            data.insert(DEFAULT_HANDLE.to_owned(), default_data.clone());
        }
        let trusted_proxies =
            catalog::config_json(config, "sso.trustedProxies", json!(["127.0.0.1", "::1"]));
        Ok(Self {
            enabled,
            default_data,
            default_user,
            data: Mutex::new(data),
            writes: Mutex::default(),
            allow_listening,
            discreet: catalog::config_bool(config, "enableDiscreetLogin", false),
            login_attempts: Limiter::new(
                catalog::config_number(config, "rateLimiting.accountsLoginMaxAttempts", 5.0),
                60,
            ),
            recover: recovery::Recovery::new(catalog::config_number(
                config,
                "rateLimiting.accountsRecoverMaxAttempts",
                5.0,
            )),
            reset: recovery::Recovery::new(catalog::config_number(
                config,
                "rateLimiting.accountsResetMaxAttempts",
                5.0,
            )),
            per_user_basic: enabled && catalog::config_bool(config, "perUserBasicAuth", false),
            basic_auth_enabled: basic_auth,
            authelia: catalog::config_bool(config, "sso.autheliaAuth", false),
            authentik: catalog::config_bool(config, "sso.authentikAuth", false),
            trusted_proxies: admission::TrustedPeers::new(&trusted_proxies),
        })
    }

    pub fn allow_listening(&self) -> bool {
        self.allow_listening
    }

    pub fn uses_per_user_basic(&self) -> bool {
        self.per_user_basic
    }

    pub fn profile_data(&self) -> Vec<Arc<UserData>> {
        self.data.lock().unwrap().values().cloned().collect()
    }

    fn data_for(&self, data_root: &Path, handle: &str) -> io::Result<Arc<UserData>> {
        let mut data = self.data.lock().unwrap();
        if let Some(profile) = data.get(handle) {
            return Ok(profile.clone());
        }
        let profile = Arc::new(UserData::new(data_root, handle)?);
        storage::create_profile_directories(&profile.profile)?;
        data.insert(handle.to_owned(), profile.clone());
        Ok(profile)
    }
}

fn now() -> u64 {
    storage::millis(SystemTime::now())
}

fn datum_path(data_root: &Path, key: &str) -> io::Result<PathBuf> {
    storage::safe_path(
        data_root,
        &["_storage", &storage::sha256_hex(key.as_bytes())],
    )
}

fn read_datum(data_root: &Path, key: &str) -> io::Result<Option<Value>> {
    match storage::read_json::<Value>(&datum_path(data_root, key)?) {
        Ok(record) if record["key"] == key => Ok(record.get("value").cloned()),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn write_datum(data_root: &Path, key: &str, value: &Value) -> io::Result<()> {
    storage::write_json(
        &datum_path(data_root, key)?,
        &json!({"key": key, "value": value, "ttl": null}),
    )
}

fn get_user(data_root: &Path, handle: &str) -> io::Result<Option<Value>> {
    Ok(read_datum(data_root, &format!("user:{handle}"))?.filter(|user| user["handle"] == handle))
}

fn save_user(data_root: &Path, user: &Value) -> io::Result<()> {
    let handle = user["handle"]
        .as_str()
        .ok_or_else(|| io::Error::other("Missing user handle"))?;
    write_datum(data_root, &format!("user:{handle}"), user)
}

pub fn recover(data_root: &Path, handle: &str, password: &str) -> io::Result<()> {
    let mut user = get_user(data_root, handle)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Unknown account"))?;
    admin::set_password(&mut user, &json!(password), false)?;
    user["enabled"] = Value::Bool(true);
    save_user(data_root, &user)
}

fn list_users(data_root: &Path) -> io::Result<Vec<Value>> {
    let dir = storage::safe_path(data_root, &["_storage"])?;
    let mut users = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let record: Value = match storage::read_json(&entry.path()) {
            Ok(record) => record,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if let Some(handle) = record["key"]
            .as_str()
            .and_then(|key| key.strip_prefix("user:"))
            && record["value"]["handle"] == handle
            && entry.file_name().to_str()
                == Some(&storage::sha256_hex(
                    record["key"].as_str().unwrap_or_default().as_bytes(),
                ))
        {
            users.push(record["value"].clone());
        }
    }
    users.sort_by_key(|user| user["created"].as_u64().unwrap_or_default());
    Ok(users)
}

fn has_password(user: &Value) -> bool {
    storage::truthy(&user["password"])
}

fn password_hash(password: &str, salt: &str) -> io::Result<String> {
    let normalized: String = password.nfc().collect();
    let mut hash = [0; 64];
    pkcs5::scrypt(
        normalized.as_bytes(),
        salt.as_bytes(),
        16_384,
        8,
        1,
        32 * 1024 * 1024,
        &mut hash,
    )
    .map_err(io::Error::other)?;
    Ok(STANDARD.encode(hash))
}

fn password_matches(user: &Value, password: &Value) -> io::Result<bool> {
    let password = password
        .as_str()
        .ok_or_else(|| io::Error::other("Invalid password type"))?;
    let salt = user["salt"]
        .as_str()
        .ok_or_else(|| io::Error::other("Invalid password salt"))?;
    let stored = user["password"]
        .as_str()
        .ok_or_else(|| io::Error::other("Invalid password hash"))?;
    let computed = password_hash(password, salt)?;
    Ok(stored.len() == computed.len() && memcmp::eq(stored.as_bytes(), computed.as_bytes()))
}

pub fn basic_user(data_root: &Path, username: &str, password: &str) -> io::Result<Option<Value>> {
    let Some(user) = get_user(data_root, username)? else {
        return Ok(None);
    };
    if storage::truthy(&user["enabled"])
        && has_password(&user)
        && password_matches(&user, &json!(password))?
    {
        Ok(Some(user))
    } else {
        Ok(None)
    }
}

fn account_version(user: &Value) -> io::Result<String> {
    let mut parts = vec![&user["handle"], &user["password"], &user["salt"]];
    if storage::truthy(&user["sessionEpoch"]) {
        parts.push(&user["sessionEpoch"]);
    }
    let input = serde_json::to_string(&parts)?;
    let mut hash = [0; 8];
    hash::hash_xof(
        hash::MessageDigest::shake_256(),
        input.as_bytes(),
        &mut hash,
    )
    .map_err(io::Error::other)?;
    Ok(hash.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn end_sessions(user: &mut Value) {
    let epoch = user["sessionEpoch"].as_u64().unwrap_or_default();
    user["sessionEpoch"] = json!(epoch.saturating_add(1));
}

#[derive(Clone)]
pub struct Session(Arc<Mutex<Value>>);

impl Session {
    pub fn read(&self) -> std::sync::MutexGuard<'_, Value> {
        self.0.lock().unwrap()
    }

    fn sign_in(&self, user: &Value) -> io::Result<()> {
        let version = account_version(user)?;
        let mut session = self.read();
        session["handle"] = user["handle"].clone();
        session["version"] = json!(version);
        session["touch"] = json!(now());
        Ok(())
    }
}

#[derive(Clone)]
pub struct Identity {
    pub app: AppState,
    user: Arc<Value>,
}

impl Identity {
    pub fn profile(&self) -> &Value {
        &self.user
    }
}

pub struct Profile(pub AppState);

impl FromRequestParts<AppState> for Profile {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _: &AppState) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Identity>()
            .map(|identity| Self(identity.app.clone()))
            .ok_or_else(forbidden)
    }
}

pub async fn identity(State(app): State<AppState>, mut request: Request, next: Next) -> Response {
    let original = crate::session(request.headers(), &app).unwrap_or_else(|| json!({}));
    let session = Session(Arc::new(Mutex::new(original.clone())));
    let mut invalidate = false;
    if !app.accounts.enabled {
        request.extensions_mut().insert(Identity {
            app: app.clone(),
            user: Arc::new(app.accounts.default_user.clone()),
        });
    } else if let Some(handle) = original["handle"].as_str() {
        let (handle, state) = (handle.to_owned(), app.clone());
        let result = storage::blocking(move || {
            let Some(user) = get_user(&state.data_root, &handle)?
                .filter(|user| storage::truthy(&user["enabled"]))
            else {
                return Ok(None);
            };
            let version = account_version(&user)?;
            let data = state.accounts.data_for(&state.data_root, &handle)?;
            Ok(Some((user, version, data)))
        })
        .await;
        match result {
            Ok(Some((user, version, user_data))) => {
                let timeout = catalog::config_number(&app.config, "sessionTimeout", -1.0);
                let touched = original["touch"].as_u64().unwrap_or_default();
                if original["version"] != version {
                    *session.read() = Value::Null;
                    invalidate = true;
                } else if timeout > 0.0
                    && (touched == 0 || now().saturating_sub(touched) as f64 > timeout * 1000.0)
                {
                    *session.read() = json!({});
                } else {
                    if request.method() == Method::GET && request.uri().path() == "/" {
                        session.read()["touch"] = json!(now());
                    }
                    request.extensions_mut().insert(Identity {
                        app: Arc::new(App {
                            user_data,
                            server: app.server.clone(),
                        }),
                        user: Arc::new(user),
                    });
                }
            }
            Ok(None) => {}
            Err(_) => return status(StatusCode::INTERNAL_SERVER_ERROR),
        }
    }
    request.extensions_mut().insert(session.clone());
    let head = request.method() == Method::HEAD;
    let mut response = if invalidate {
        forbidden()
    } else {
        next.run(request).await
    };
    let value = session.read();
    if *value != original
        && response
            .extensions()
            .get::<crate::plugin_host::PluginSessionWritten>()
            .is_none()
    {
        match crate::session_cookie(&app, &value) {
            Ok((cookie, signature)) => {
                response.headers_mut().append(header::SET_COOKIE, cookie);
                response.headers_mut().append(header::SET_COOKIE, signature);
            }
            Err(error) => return error.into_response(),
        }
    }
    if head {
        *response.body_mut() = axum::body::Body::empty();
    }
    response
}

fn status(status: StatusCode) -> Response {
    (status, status.canonical_reason().unwrap_or_default()).into_response()
}

pub fn forbidden() -> Response {
    status(StatusCode::FORBIDDEN)
}

pub async fn require_login(request: Request, next: Next) -> Response {
    if request.extensions().get::<Identity>().is_none() {
        return forbidden();
    }
    next.run(request).await
}

fn query_is_truthy(query: Option<&str>, name: &str) -> bool {
    let Some(query) = query else { return false };
    let mut values = url::form_urlencoded::parse(query.as_bytes()).filter(|(key, _)| key == name);
    values
        .next()
        .is_some_and(|(_, value)| !value.is_empty() || values.next().is_some())
}

fn redirect(headers: &HeaderMap, location: String) -> Response {
    // Express sends a short HTML or plain-text response according to Accept.
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("*/*");
    let body = if accept.starts_with("text/html") {
        let escaped = location
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&#39;");
        Html(format!("Found. Redirecting to {escaped}")).into_response()
    } else {
        format!("Found. Redirecting to {location}").into_response()
    };
    let mut response = body;
    *response.status_mut() = StatusCode::FOUND;
    if let Ok(location) = location.parse() {
        response.headers_mut().insert(header::LOCATION, location);
    }
    response
        .headers_mut()
        .insert(header::VARY, "Accept".parse().expect("valid Accept header"));
    response
}

pub async fn home(State(app): State<AppState>, request: Request) -> Response {
    if app.accounts.enabled && request.extensions().get::<Identity>().is_none() {
        let tail = request
            .uri()
            .query()
            .filter(|query| !query.is_empty())
            .unwrap_or_default();
        let location = if tail.is_empty() {
            "/login".to_owned()
        } else {
            format!("/login?{tail}")
        };
        return redirect(request.headers(), location);
    }
    serve_document(&app, request, "index.html").await
}

async fn serve_document(app: &App, request: Request, name: &str) -> Response {
    match ServeFile::new(app.root.join("public").join(name))
        .oneshot(request)
        .await
    {
        Ok(response) => response.into_response(),
        Err(error) => match error {},
    }
}

pub async fn login_page(
    State(app): State<AppState>,
    Extension(session): Extension<Session>,
    request: Request,
) -> Response {
    if !app.accounts.enabled {
        return redirect(request.headers(), "/".into());
    }
    if request.extensions().get::<Identity>().is_none()
        && !query_is_truthy(request.uri().query(), "noauto")
    {
        let state = app.clone();
        let headers = request.headers().clone();
        let trusted = app.accounts.trusted_proxies.matches(&request);
        let automatic = storage::blocking(move || {
            let users = list_users(&state.data_root)?;
            if let [user] = users.as_slice()
                && !has_password(user)
            {
                return Ok(Some(user.clone()));
            }
            if trusted {
                for (enabled, name) in [
                    (state.accounts.authelia, "remote-user"),
                    (state.accounts.authentik, "x-authentik-username"),
                ] {
                    if enabled
                        && let Some(handle) =
                            headers.get(name).and_then(|header| header.to_str().ok())
                        && let Some(user) = get_user(&state.data_root, &handle.to_lowercase())?
                        && storage::truthy(&user["enabled"])
                    {
                        return Ok(Some(user));
                    }
                }
            }
            if state.accounts.basic_auth_enabled
                && state.accounts.per_user_basic
                && let Some((handle, password)) = admission::basic_credentials(&headers)
            {
                return Ok(basic_user(&state.data_root, &handle, &password)?);
            }
            Ok(None)
        })
        .await;
        if let Ok(Some(user)) = automatic
            && session.sign_in(&user).is_ok()
        {
            return redirect(request.headers(), "/".into());
        }
    }
    serve_document(&app, request, "login.html").await
}

pub async fn ping(Extension(session): Extension<Session>, request: Request) -> StatusCode {
    if query_is_truthy(request.uri().query(), "extend") {
        session.read()["touch"] = json!(now());
    }
    StatusCode::NO_CONTENT
}

struct Limiter {
    limit: Option<u64>,
    window: Duration,
    attempts: Mutex<HashMap<String, (u64, Instant)>>,
}

impl Limiter {
    fn new(limit: f64, seconds: u64) -> Self {
        Self {
            limit: (limit > 0.0).then_some(limit as u64),
            window: Duration::from_secs(seconds),
            attempts: Mutex::default(),
        }
    }

    fn consume(&self, key: &str) -> Result<(), u64> {
        let Some(limit) = self.limit else {
            return Ok(());
        };
        let now = Instant::now();
        let mut attempts = self.attempts.lock().unwrap();
        if attempts.len() > 1024 {
            attempts.retain(|_, (_, expires)| *expires > now);
        }
        let (count, expires) = attempts
            .entry(key.to_owned())
            .or_insert((0, now + self.window));
        if *expires <= now {
            (*count, *expires) = (0, now + self.window);
        }
        *count = count.saturating_add(1);
        if *count > limit {
            return Err(expires.saturating_duration_since(now).as_secs_f64().ceil() as u64);
        }
        Ok(())
    }

    fn clear(&self, key: &str) {
        self.attempts.lock().unwrap().remove(key);
    }

    fn blocked(&self, key: &str) -> Option<u64> {
        let limit = self.limit?;
        let attempts = self.attempts.lock().unwrap();
        let (count, expires) = attempts.get(key)?;
        let now = Instant::now();
        (*count > limit && *expires > now)
            .then(|| expires.duration_since(now).as_secs_f64().ceil() as u64)
    }
}

fn error(status: StatusCode, message: &'static str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

fn body_error() -> Response {
    error(StatusCode::BAD_REQUEST, "Missing required fields")
}

fn rate_limited(seconds: u64, message: &'static str) -> Response {
    let mut response = error(StatusCode::TOO_MANY_REQUESTS, message);
    if let Ok(value) = seconds.to_string().parse() {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

fn account_result(result: ApiResult<Response>) -> Response {
    result.unwrap_or_else(|_| status(StatusCode::INTERNAL_SERVER_ERROR))
}

pub fn public_routes() -> Router<AppState> {
    Router::new()
        .route("/api/users/list", post(public_list))
        .route("/api/users/login", post(login))
        .route("/api/users/recover-step1", post(recovery::recover_start))
        .route("/api/users/recover-step2", post(recovery::recover_finish))
}

pub fn private_routes() -> Router<AppState> {
    Router::new()
        .route("/api/users/me", get(me))
        .route("/api/users/logout", post(logout))
        .route("/api/users/backup", post(backup::download))
        .route("/api/users/reset-step1", post(recovery::reset_start))
        .route("/api/users/reset-step2", post(recovery::reset_finish))
        .route("/api/users/reset-settings", post(recovery::reset_settings))
        .route("/api/users/get", post(admin::admin_list))
        .route("/api/users/create", post(admin::create))
        .route("/api/users/delete", post(admin::delete))
        .route("/api/users/slugify", post(admin::slugify))
        .route("/api/users/enable", post(admin::enable))
        .route("/api/users/disable", post(admin::disable))
        .route("/api/users/promote", post(admin::promote))
        .route("/api/users/demote", post(admin::demote))
        .route("/api/users/change-name", post(admin::change_name))
        .route("/api/users/change-password", post(admin::change_password))
        .route("/api/users/change-avatar", post(admin::change_avatar))
}

async fn login(
    State(app): State<AppState>,
    Extension(session): Extension<Session>,
    request: Request,
) -> Response {
    let key = app.admission.rate_key(&request);
    let Ok(Json(body)) = request.extract::<Json<Value>, _>().await else {
        return body_error();
    };
    if !storage::truthy(&body["handle"]) {
        return body_error();
    }
    if let Err(seconds) = app.accounts.login_attempts.consume(&key) {
        return rate_limited(
            seconds,
            "Too many attempts. Try again later or recover your password.",
        );
    }
    account_result(
        storage::blocking(move || {
            let handle = storage::string_coercion(body.get("handle"));
            let Some(user) = get_user(&app.data_root, &handle)? else {
                return Ok(incorrect_credentials());
            };
            if !storage::truthy(&user["enabled"]) {
                return Ok(error(StatusCode::FORBIDDEN, "User is disabled"));
            }
            if has_password(&user) && !password_matches(&user, &body["password"])? {
                return Ok(incorrect_credentials());
            }
            session.sign_in(&user)?;
            app.accounts.login_attempts.clear(&key);
            Ok(Json(json!({ "handle": user["handle"] })).into_response())
        })
        .await,
    )
}

fn incorrect_credentials() -> Response {
    error(StatusCode::FORBIDDEN, "Incorrect credentials")
}

async fn logout(
    Profile(app): Profile,
    Extension(session): Extension<Session>,
) -> ApiResult<StatusCode> {
    storage::blocking(move || {
        let _lock = app.accounts.writes.lock().unwrap();
        if let Some(mut user) = get_user(&app.data_root, &app.user_data.handle)? {
            end_sessions(&mut user);
            save_user(&app.data_root, &user)?;
        }
        *session.read() = Value::Null;
        Ok(StatusCode::NO_CONTENT)
    })
    .await
}

async fn me(Extension(identity): Extension<Identity>) -> Response {
    account_result(
        storage::blocking(move || {
            Ok(Json(user_view(&identity.app, &identity.user, true, false)).into_response())
        })
        .await,
    )
}

async fn public_list(State(app): State<AppState>) -> Response {
    if app.accounts.discreet {
        return StatusCode::NO_CONTENT.into_response();
    }
    account_result(
        storage::blocking(move || {
            let users: Vec<_> = list_users(&app.data_root)?
                .iter()
                .filter(|user| storage::truthy(&user["enabled"]))
                .map(|user| user_view(&app, user, false, false))
                .collect();
            Ok(Json(users).into_response())
        })
        .await,
    )
}

fn user_view(app: &App, user: &Value, admin: bool, enabled: bool) -> Value {
    let handle = user["handle"].as_str().unwrap_or(DEFAULT_HANDLE);
    let avatar = avatar(&app.data_root, handle).unwrap_or_else(|| "/img/default-user.png".into());
    let mut view = json!({"avatar": avatar, "password": has_password(user)});
    for key in ["handle", "name", "created", "admin", "enabled"] {
        if (key != "admin" || admin)
            && (key != "enabled" || enabled)
            && let Some(value) = user.get(key)
        {
            view[key] = value.clone();
        }
    }
    view
}

fn avatar(data_root: &Path, handle: &str) -> Option<String> {
    if let Ok(Some(Value::String(avatar))) = read_datum(data_root, &format!("avatar:{handle}"))
        && !avatar.is_empty()
    {
        return Some(avatar);
    }
    let profile = storage::safe_path(data_root, &[handle]).ok()?;
    let settings: Value =
        storage::read_json(&storage::safe_path(&profile, &["settings.json"]).ok()?).ok()?;
    let avatar = settings["power_user"]["default_persona"]
        .as_str()
        .filter(|name| !name.is_empty())
        .or_else(|| settings["user_avatar"].as_str())?;
    let file = storage::safe_path(
        &profile,
        &["User Avatars", &storage::sanitize_filename(avatar)],
    )
    .ok()?;
    let mime = mime_guess::from_path(&file).first_raw().unwrap_or("false");
    Some(format!(
        "data:{mime};base64,{}",
        STANDARD.encode(fs::read(file).ok()?)
    ))
}

impl Identity {
    pub fn is_admin(&self) -> bool {
        storage::truthy(&self.user["admin"])
    }

    fn is_self(&self, body: &Value) -> bool {
        body["handle"] == self.user["handle"]
    }

    fn can_edit(&self, body: &Value) -> bool {
        self.is_admin() || self.is_self(body)
    }
}
