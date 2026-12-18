mod assets;
mod helper;
mod helper_assets;
pub(crate) mod repository;

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};

use axum::{
    Extension, Json, Router,
    extract::{Request, State},
    http::StatusCode,
    middleware::{Next, from_fn_with_state},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

use crate::{App, AppState, accounts::Identity, catalog, storage};

use repository::{Backend, Repository};

pub use assets::asset;

const SYSTEM: &str = "public/scripts/extensions";
const GLOBAL: &str = "public/scripts/extensions/third-party";
const NAME_ERROR: &str = "Bad Request: A valid extensionName is required in the request body.";
const INTERNAL_ERROR: &str = "Internal Server Error. Check the server logs for more details.";

pub struct ExtensionState {
    enabled: bool,
    cache_assets: bool,
    clean_helper_events: bool,
    helper_entries: helper_assets::HelperCache,
    backend: Backend,
    operations: Mutex<HashMap<PathBuf, Weak<AsyncMutex<()>>>>,
}

impl ExtensionState {
    pub fn from_config(config: &serde_yaml::Value) -> Self {
        Self {
            enabled: catalog::config_bool(config, "extensions.enabled", true),
            cache_assets: catalog::config_bool(config, "performance.cacheExtensionAssets", true),
            clean_helper_events: catalog::config_bool(
                config,
                "performance.tavernHelperEventCleanup",
                true,
            ),
            helper_entries: helper_assets::HelperCache::default(),
            backend: Backend::parse(catalog::config_text(config, "git.backend").as_deref()),
            operations: Mutex::default(),
        }
    }

    async fn lock(&self, path: &Path) -> OwnedMutexGuard<()> {
        let lock = {
            let mut operations = self.operations.lock().unwrap();
            if let Some(active) = operations.get(path).and_then(Weak::upgrade) {
                active
            } else {
                operations.retain(|_, lock| lock.strong_count() > 0);
                let lock = Arc::new(AsyncMutex::new(()));
                operations.insert(path.to_owned(), Arc::downgrade(&lock));
                lock
            }
        };
        lock.lock_owned().await
    }
}

pub fn routes(state: AppState) -> Router<AppState> {
    Router::new().nest(
        "/api/extensions",
        Router::new()
            .route("/discover", get(discover))
            .route("/install", post(install))
            .route("/update", post(update))
            .route("/branches", post(branches))
            .route("/switch", post(switch))
            .route("/move", post(move_extension))
            .route("/version", post(version))
            .route("/delete", post(delete))
            .fallback(crate::api_not_found)
            .layer(from_fn_with_state(state, feature_guard)),
    )
}

async fn feature_guard(State(app): State<AppState>, request: Request, next: Next) -> Response {
    if app.extensions.enabled {
        next.run(request).await
    } else {
        not_found()
    }
}

struct ExtensionPath {
    file: PathBuf,
    displayed: PathBuf,
}

impl ExtensionPath {
    fn new(app: &App, global: bool, name: &str) -> io::Result<Self> {
        let base = if global {
            app.root.join(GLOBAL)
        } else {
            storage::safe_path(&app.user_data.profile, &["extensions"])?
        };
        let file = storage::safe_path(&base, &[name])?;
        let displayed = if global {
            Path::new(GLOBAL).join(name)
        } else {
            file.clone()
        };
        Ok(Self { file, displayed })
    }

    async fn exists(&self) -> bool {
        tokio::fs::try_exists(&self.file).await.unwrap_or(false)
    }

    fn missing(&self) -> Response {
        text(
            StatusCode::NOT_FOUND,
            format!("Directory does not exist at {}", self.displayed.display()),
        )
    }
}

fn text(status: StatusCode, body: impl Into<String>) -> Response {
    (status, Html(body.into())).into_response()
}

fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "Not Found").into_response()
}

fn internal(error: impl std::fmt::Display) -> Response {
    eprintln!("Extension operation failed: {error}");
    text(StatusCode::INTERNAL_SERVER_ERROR, INTERNAL_ERROR)
}

fn missing_name() -> Response {
    text(StatusCode::BAD_REQUEST, NAME_ERROR)
}

fn forbidden_operation(action: &str) -> Response {
    text(
        StatusCode::FORBIDDEN,
        format!("Forbidden: No permission to {action}."),
    )
}

fn extension_name(body: &Value) -> Option<String> {
    let name = storage::sanitize_filename(body["extensionName"].as_str()?);
    (!name.is_empty()).then_some(name)
}

fn global(body: &Value) -> bool {
    storage::truthy(&body["global"])
}

async fn discover(Extension(identity): Extension<Identity>) -> Response {
    let app = identity.app;
    let result = tokio::task::spawn_blocking(move || -> io::Result<Vec<Value>> {
        let system = app.root.join(SYSTEM);
        let global = app.root.join(GLOBAL);
        let local = storage::safe_path(&app.user_data.profile, &["extensions"])?;
        fs::create_dir_all(&local)?;
        fs::create_dir_all(&global)?;
        let mut extensions = Vec::new();
        for name in discover_in(&system, true)? {
            extensions.push(json!({ "type": "system", "name": name }));
        }
        let local = discover_in(&local, false)?;
        let local_names: HashSet<_> = local.iter().map(String::as_str).collect();
        for name in &local {
            extensions.push(json!({ "type": "local", "name": format!("third-party/{name}") }));
        }
        for name in discover_in(&global, false)? {
            if !local_names.contains(name.as_str()) {
                extensions.push(json!({ "type": "global", "name": format!("third-party/{name}") }));
            }
        }
        Ok(extensions)
    })
    .await;
    result
        .map_err(io::Error::other)
        .and_then(|inner| inner)
        .map_or_else(internal, |extensions| Json(extensions).into_response())
}

fn discover_in(base: &Path, system: bool) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(base)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if entry.file_type()?.is_dir()
            && !(system && name == "third-party")
            && entry.path().join("manifest.json").is_file()
        {
            names.push(name);
        }
    }
    names.sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
    Ok(names)
}

async fn install(Extension(identity): Extension<Identity>, body: Option<Json<Value>>) -> Response {
    let body = body.map_or(Value::Null, |Json(body)| body);
    let global = global(&body);
    if global && !identity.is_admin() {
        return forbidden_operation("install global extensions");
    }
    let Ok(url) = url::Url::parse(&storage::string_coercion(body.get("url"))) else {
        return text(
            StatusCode::BAD_REQUEST,
            "Bad Request: A valid URL is required in the request body.",
        );
    };
    if !matches!(url.scheme(), "http" | "https") {
        return text(
            StatusCode::BAD_REQUEST,
            "Bad Request: Only HTTP and HTTPS protocols are supported for the Extension URL.",
        );
    }
    let name = url
        .path()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default();
    let name = storage::sanitize_filename(if name == ".git" {
        name
    } else {
        name.strip_suffix(".git").unwrap_or(name)
    });
    if name.is_empty() {
        return text(
            StatusCode::BAD_REQUEST,
            "Could not determine the extension name from the URL. Please provide a valid git repository URL.",
        );
    }
    let branch = if storage::truthy(&body["branch"]) {
        let Some(branch) = body["branch"].as_str() else {
            return internal("Invalid extension branch type");
        };
        Some(branch.to_owned())
    } else {
        None
    };
    tokio::spawn(async move {
        install_extension(&identity.app, global, &name, &url, branch.as_deref()).await
    })
    .await
    .map_err(io::Error::other)
    .and_then(|result| result)
    .unwrap_or_else(internal)
}

async fn install_extension(
    app: &App,
    global: bool,
    name: &str,
    url: &url::Url,
    branch: Option<&str>,
) -> io::Result<Response> {
    let destination = ExtensionPath::new(app, global, name)?;
    let _operation = app.extensions.lock(&destination.file).await;
    if destination.exists().await {
        return Ok(text(
            StatusCode::CONFLICT,
            format!(
                "Directory already exists at {}",
                destination.displayed.display()
            ),
        ));
    }
    let parent = destination
        .file
        .parent()
        .ok_or_else(|| io::Error::other("Missing extension directory"))?;
    tokio::fs::create_dir_all(parent).await?;
    let staging = tempfile::Builder::new()
        .prefix(".extension-install-")
        .tempdir_in(parent)?;
    let checkout = staging.path().join("checkout");
    app.extensions
        .backend
        .clone(url.as_str(), &checkout, branch)
        .await?;
    let manifest = storage::safe_path(&checkout, &["manifest.json"])?;
    let contents = tokio::fs::read(&manifest).await?;
    let manifest: Map<String, Value> =
        serde_json::from_slice(&contents).map_err(io::Error::other)?;
    let mut response = Map::new();
    for field in ["version", "author", "display_name"] {
        if let Some(value) = manifest.get(field) {
            response.insert(field.to_owned(), value.clone());
        }
    }
    response.insert("extensionPath".into(), json!(destination.displayed));
    response.insert("folderName".into(), json!(name));
    tokio::fs::rename(&checkout, &destination.file).await?;
    Ok(Json(response).into_response())
}

async fn existing_path(
    identity: &Identity,
    body: &Value,
    name: &str,
    admin_verb: Option<&str>,
) -> Result<(ExtensionPath, OwnedMutexGuard<()>), Response> {
    let global = global(body);
    if global
        && !identity.is_admin()
        && let Some(verb) = admin_verb
    {
        return Err(forbidden_operation(verb));
    }
    let path = ExtensionPath::new(&identity.app, global, name).map_err(internal)?;
    let operation = identity.app.extensions.lock(&path.file).await;
    if !path.exists().await {
        return Err(path.missing());
    }
    Ok((path, operation))
}

async fn version(Extension(identity): Extension<Identity>, body: Option<Json<Value>>) -> Response {
    let body = body.map_or(Value::Null, |Json(body)| body);
    let Some(name) = extension_name(&body) else {
        return missing_name();
    };
    let (path, _operation) = match existing_path(&identity, &body, &name, None).await {
        Ok(value) => value,
        Err(response) => return response,
    };
    let repository = Repository::new(path.file);
    let Ok(commit) = repository.head().await else {
        return Json(json!({"currentBranchName": "", "currentCommitHash": "", "isUpToDate": true, "remoteUrl": ""})).into_response();
    };
    repository
        .status(commit)
        .await
        .map_or_else(internal, |status| {
            Json(json!({
                "currentBranchName": status.branch,
                "currentCommitHash": status.commit,
                "isUpToDate": status.is_up_to_date,
                "remoteUrl": status.remote_url,
            }))
            .into_response()
        })
}

async fn update(Extension(identity): Extension<Identity>, body: Option<Json<Value>>) -> Response {
    let body = body.map_or(Value::Null, |Json(body)| body);
    let Some(name) = extension_name(&body) else {
        return missing_name();
    };
    let (path, _operation) =
        match existing_path(&identity, &body, &name, Some("update global extensions")).await {
            Ok(value) => value,
            Err(response) => return response,
        };
    let repository = Repository::new(path.file);
    let result = async {
        let status = repository.status(repository.head().await?).await?;
        if !status.is_up_to_date {
            repository.pull(&status.branch).await?;
        }
        let commit = repository.head().await?;
        Ok::<_, io::Error>(json!({
            "shortCommitHash": commit.get(..7).unwrap_or(&commit),
            "extensionPath": path.displayed,
            "isUpToDate": status.is_up_to_date,
            "remoteUrl": status.remote_url,
        }))
    }
    .await;
    result.map_or_else(internal, |result| Json(result).into_response())
}

async fn branches(Extension(identity): Extension<Identity>, body: Option<Json<Value>>) -> Response {
    let body = body.map_or(Value::Null, |Json(body)| body);
    let Some(name) = extension_name(&body) else {
        return missing_name();
    };
    let (path, _operation) = match existing_path(
        &identity,
        &body,
        &name,
        Some("list branches of global extensions"),
    )
    .await
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    let repository = Repository::new(path.file);
    let result = async {
        repository.head().await?;
        repository.refresh_all().await?;
        let mut branches = repository.branches(false).await?;
        branches.extend(repository.branches(true).await?);
        Ok::<_, io::Error>(branches)
    }
    .await;
    result.map_or_else(internal, |result| Json(result).into_response())
}

async fn switch(Extension(identity): Extension<Identity>, body: Option<Json<Value>>) -> Response {
    let body = body.map_or(Value::Null, |Json(body)| body);
    if !body["extensionName"].is_string() {
        return missing_name();
    }
    let Some(name) = extension_name(&body).filter(|_| storage::truthy(&body["branch"])) else {
        return text(
            StatusCode::BAD_REQUEST,
            "Bad Request: A valid extensionName and branch are required in the request body.",
        );
    };
    let (path, _operation) = match existing_path(
        &identity,
        &body,
        &name,
        Some("switch branches of global extensions"),
    )
    .await
    {
        Ok(value) => value,
        Err(response) => return response,
    };
    let repository = Repository::new(path.file);
    let result = async {
        repository.head().await?;
        let local = repository.branches(false).await?;
        let requested = storage::string_coercion(body.get("branch"));
        if let Some(branch) = body["branch"]
            .as_str()
            .and_then(|branch| branch.strip_prefix("origin/"))
        {
            let exists = local.iter().any(|known| known.name == branch);
            repository
                .checkout(branch, (!exists).then_some(&requested))
                .await?;
        } else if let Some(branch) = local.iter().find(|branch| body["branch"] == branch.name) {
            if !branch.current {
                repository.checkout(&branch.name, None).await?;
            }
        } else {
            return Ok(text(
                StatusCode::NOT_FOUND,
                format!("Branch {requested} does not exist locally"),
            ));
        }
        Ok::<_, io::Error>(StatusCode::NO_CONTENT.into_response())
    }
    .await;
    result.unwrap_or_else(internal)
}

async fn delete(Extension(identity): Extension<Identity>, body: Option<Json<Value>>) -> Response {
    let body = body.map_or(Value::Null, |Json(body)| body);
    let Some(name) = extension_name(&body) else {
        return missing_name();
    };
    let (path, _operation) =
        match existing_path(&identity, &body, &name, Some("delete global extensions")).await {
            Ok(value) => value,
            Err(response) => return response,
        };
    let result = async {
        if tokio::fs::metadata(&path.file).await?.is_dir() {
            tokio::fs::remove_dir_all(path.file).await?;
        } else {
            tokio::fs::remove_file(path.file).await?;
        }
        Ok::<_, io::Error>(text(
            StatusCode::OK,
            format!("Extension has been deleted at {}", path.displayed.display()),
        ))
    }
    .await;
    result.unwrap_or_else(internal)
}

async fn move_extension(
    Extension(identity): Extension<Identity>,
    body: Option<Json<Value>>,
) -> Response {
    let body = body.map_or(Value::Null, |Json(body)| body);
    if !body["extensionName"].is_string() {
        return missing_name();
    }
    let Some(name) = extension_name(&body)
        .filter(|_| storage::truthy(&body["source"]) && storage::truthy(&body["destination"]))
    else {
        return text(
            StatusCode::BAD_REQUEST,
            "Bad Request: A valid extensionName, source, and destination are required in the request body.",
        );
    };
    if !identity.is_admin() {
        return forbidden_operation("move extensions");
    }
    move_between(
        &identity.app,
        &name,
        body["source"] == "global",
        body["destination"] == "global",
    )
    .await
    .unwrap_or_else(internal)
}

async fn move_between(
    app: &App,
    name: &str,
    source: bool,
    destination: bool,
) -> io::Result<Response> {
    let source = ExtensionPath::new(app, source, name)?.file;
    let destination = ExtensionPath::new(app, destination, name)?.file;
    let (first, second) = if source <= destination {
        (&source, &destination)
    } else {
        (&destination, &source)
    };
    let first_guard = app.extensions.lock(first).await;
    let second_guard = if first != second {
        Some(app.extensions.lock(second).await)
    } else {
        None
    };
    tokio::task::spawn_blocking(move || {
        let _guards = (first_guard, second_guard);
        if !source.is_dir() {
            return Ok(text(
                StatusCode::NOT_FOUND,
                "Source directory does not exist.",
            ));
        }
        if destination.exists() {
            return Ok(text(
                StatusCode::CONFLICT,
                "Destination directory already exists.",
            ));
        }
        let parent = destination
            .parent()
            .ok_or_else(|| io::Error::other("Missing extension directory"))?;
        fs::create_dir_all(parent)?;
        match fs::rename(&source, &destination) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
                move_across_devices(&source, &destination, parent)?;
            }
            Err(error) => return Err(error),
        }
        Ok(StatusCode::NO_CONTENT.into_response())
    })
    .await
    .map_err(io::Error::other)?
}

fn move_across_devices(source: &Path, destination: &Path, parent: &Path) -> io::Result<()> {
    let staging = tempfile::tempdir_in(parent)?;
    let copy = staging.path().join("copy");
    copy_tree(source, &copy)?;
    let source_parent = source
        .parent()
        .ok_or_else(|| io::Error::other("Missing extension directory"))?;
    let retired = tempfile::tempdir_in(source_parent)?;
    let original = retired.path().join("original");
    fs::rename(source, &original)?;
    if let Err(error) = fs::rename(copy, destination) {
        if let Err(rollback) = fs::rename(&original, source) {
            let preserved = retired.keep();
            return Err(io::Error::other(format!(
                "{error}. Original preserved in {}: {rollback}",
                preserved.display()
            )));
        }
        return Err(error);
    }
    Ok(())
}

fn copy_tree(source: &Path, destination: &Path) -> io::Result<()> {
    fs::create_dir(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), target)?;
        } else if kind.is_symlink() {
            let link = fs::read_link(entry.path())?;
            #[cfg(unix)]
            std::os::unix::fs::symlink(link, target)?;
            #[cfg(windows)]
            {
                use std::os::windows::fs::FileTypeExt;
                if kind.is_symlink_dir() {
                    std::os::windows::fs::symlink_dir(link, target)?;
                } else {
                    std::os::windows::fs::symlink_file(link, target)?;
                }
            }
        }
    }
    fs::set_permissions(destination, fs::metadata(source)?.permissions())
}
