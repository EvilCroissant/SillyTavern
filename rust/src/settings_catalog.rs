// Adapted from TavernSprint (SanQianQVQ), a6195eb. SPDX-License-Identifier: AGPL-3.0-only
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    fs::{self, File, Metadata},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Instant,
};

use axum::{
    Json, Router,
    extract::Path as RoutePath,
    http::{StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};
use uuid::Uuid;

use crate::{App, AppState, accounts::Profile, js_locale, storage};

const INDEX_VERSION: u32 = 2;
const PAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_SNAPSHOTS: usize = 32;
const MAX_WATCH_HINTS: usize = 1024;

type Result<T> = std::result::Result<T, CatalogError>;

#[derive(Clone, Copy)]
struct CatalogError(StatusCode, &'static str);

const INTERNAL: CatalogError = CatalogError(StatusCode::INTERNAL_SERVER_ERROR, "CATALOG_ERROR");
const UNSAFE_DIRECTORY: CatalogError =
    CatalogError(StatusCode::INTERNAL_SERVER_ERROR, "UNSAFE_ENTITY_PATH");
const UNSAFE_FILE: CatalogError = CatalogError(StatusCode::FORBIDDEN, "UNSAFE_ENTITY_PATH");
const NOT_FOUND: CatalogError = CatalogError(StatusCode::NOT_FOUND, "ENTITY_NOT_FOUND");
const CHANGED: CatalogError = CatalogError(StatusCode::CONFLICT, "ENTITY_CHANGED");
const STALE_PAGE: CatalogError = CatalogError(StatusCode::CONFLICT, "ENTITY_CATALOG_CHANGED");
const INVALID_ID: CatalogError = CatalogError(StatusCode::BAD_REQUEST, "INVALID_ENTITY_ID");
const INVALID_QUERY: CatalogError = CatalogError(StatusCode::BAD_REQUEST, "INVALID_QUERY");
const INVALID_CURSOR: CatalogError = CatalogError(StatusCode::BAD_REQUEST, "INVALID_CURSOR");
const QUEUE_FULL: CatalogError = CatalogError(StatusCode::TOO_MANY_REQUESTS, "ENTITY_QUEUE_FULL");

impl From<io::Error> for CatalogError {
    fn from(error: io::Error) -> Self {
        eprintln!("Settings catalog: {error}");
        INTERNAL
    }
}

#[derive(Clone, Copy)]
struct Collection {
    name: &'static str,
    directory: &'static str,
    raw: bool,
}

impl Collection {
    fn find(name: &str) -> Option<Self> {
        let (name, directory, raw) = match name {
            "novelai" => ("novelai", "NovelAI Settings", true),
            "openai" => ("openai", "OpenAI Settings", true),
            "textgen" => ("textgen", "TextGen Settings", true),
            "koboldai" => ("koboldai", "KoboldAI Settings", true),
            "instruct" => ("instruct", "instruct", false),
            "context" => ("context", "context", false),
            "sysprompt" => ("sysprompt", "sysprompt", false),
            "reasoning" => ("reasoning", "reasoning", false),
            "quickreplies" => ("quickreplies", "QuickReplies", false),
            _ => return None,
        };
        Some(Self {
            name,
            directory,
            raw,
        })
    }

    fn quick_replies(self) -> bool {
        self.name == "quickreplies"
    }

    fn projection_revision(self) -> &'static str {
        if self.quick_replies() {
            "2"
        } else {
            "preset-v1"
        }
    }

    fn descriptor(
        self,
        id: &str,
        revision: &str,
        value: &Value,
    ) -> std::result::Result<Value, &'static str> {
        let name = if self.raw {
            json!(id.strip_suffix(".json").unwrap_or(id))
        } else {
            value["name"].clone()
        };
        let mut metadata = if self.quick_replies() {
            quick_reply_metadata(value).ok_or("INVALID_QR_SET")?
        } else {
            json!({
                "version": 1,
                "namePresent": self.raw || value.get("name").is_some(),
                "bodyKind": if self.raw { "json-string" } else { "json-value" },
            })
        };
        if self.name == "instruct"
            && let Some(regex) = value.get("activation_regex")
        {
            metadata["activation_regex"] = regex.clone();
        }
        Ok(json!({ "id": id, "name": name, "revision": revision, "metadata": metadata }))
    }
}

pub(super) fn lazy_presets(app: &App) -> bool {
    super::config_bool(&app.config, "performance.lazyLoadPresets", false)
}

pub(super) fn lazy_quick_replies(app: &App) -> bool {
    super::config_bool(&app.config, "performance.lazyLoadQuickReplies", false)
}

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/settings/catalog/{collection}/status",
            get(read_status),
        )
        .route("/api/settings/catalog/{collection}/query", post(query))
        .route("/api/settings/catalog/{collection}/get", post(get_entity))
}

pub(super) fn express_status(code: StatusCode) -> Response {
    (code, Html(code.canonical_reason().unwrap_or_default())).into_response()
}

async fn respond(
    app: &App,
    name: &str,
    run: impl AsyncFnOnce(Arc<Catalog>) -> Result<(StatusCode, Value)>,
) -> Response {
    let Some(collection) = Collection::find(name) else {
        return express_status(StatusCode::NOT_FOUND);
    };
    let enabled = if collection.quick_replies() {
        lazy_quick_replies(app)
    } else {
        lazy_presets(app)
    };
    if !enabled {
        return express_status(StatusCode::SERVICE_UNAVAILABLE);
    }
    let user = app.user_data.profile.clone();
    let cache = app.data_root.join("_cache/settings-catalog");
    let result = match blocking(move || Catalog::open(collection, &user, &cache)).await {
        Ok(catalog) => run(catalog).await,
        Err(error) => Err(error),
    };
    let (code, body) = result.unwrap_or_else(|error| (error.0, json!({ "code": error.1 })));
    (
        code,
        [(header::CACHE_CONTROL, "private, no-store")],
        Json(body),
    )
        .into_response()
}

async fn read_status(Profile(app): Profile, RoutePath(name): RoutePath<String>) -> Response {
    respond(&app, &name, async |catalog| {
        catalog.refresh(false).await?;
        let status = catalog.status(&catalog.state.lock().unwrap());
        Ok((StatusCode::OK, status))
    })
    .await
}

async fn query(
    Profile(app): Profile,
    RoutePath(name): RoutePath<String>,
    body: Option<Json<Value>>,
) -> Response {
    respond(&app, &name, async move |catalog| {
        let body = body.map_or_else(|| json!({}), |Json(value)| value);
        let limit = match body.get("limit") {
            None => 50,
            Some(value) => value
                .as_f64()
                .filter(|n| *n >= 1.0 && *n <= 100.0 && n.fract() == 0.0)
                .ok_or(INVALID_QUERY)? as usize,
        };
        let cursor = match body.get("cursor") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) if text.is_empty() => None,
            Some(Value::String(text)) => Some(Cursor::decode(text, limit)?),
            Some(_) => return Err(INVALID_QUERY),
        };
        catalog.refresh(true).await?;
        blocking(move || catalog.page(limit, cursor)).await
    })
    .await
}

async fn get_entity(
    Profile(app): Profile,
    RoutePath(name): RoutePath<String>,
    body: Option<Json<Value>>,
) -> Response {
    respond(&app, &name, async move |catalog| {
        let id = body
            .as_ref()
            .and_then(|Json(value)| value["id"].as_str())
            .filter(|id| valid_id(id))
            .ok_or(INVALID_ID)?
            .to_owned();
        let wanted = body
            .as_ref()
            .and_then(|Json(value)| value.get("revision"))
            .map(|value| value.as_str().map(str::to_owned).ok_or(INVALID_ID))
            .transpose()?;
        let before = {
            let source = catalog.source.clone();
            let id = id.clone();
            blocking(move || source.revision(&id))
                .await?
                .ok_or(NOT_FOUND)?
        };
        if wanted.is_some_and(|revision| revision != before) {
            return Err(CHANGED);
        }
        let permit = read_permit(false).await?;
        blocking(move || {
            let _permit = permit;
            catalog.cache.validate()?;
            let (text, revision) = catalog.read_body(&id)?;
            if revision != before {
                return Err(CHANGED);
            }
            let value: Value = serde_json::from_str(&text)
                .map_err(|_| CatalogError(StatusCode::UNPROCESSABLE_ENTITY, "INVALID_JSON"))?;
            let body = if catalog.collection.raw {
                Value::String(text)
            } else {
                value
            };
            Ok((
                StatusCode::OK,
                json!({ "id": id, "revision": revision, "body": body }),
            ))
        })
        .await
    })
    .await
}

async fn blocking<T: Send + 'static>(
    task: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|_| INTERNAL)?
}

async fn read_permit(internal: bool) -> Result<OwnedSemaphorePermit> {
    static READERS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    static QUEUE: AtomicUsize = AtomicUsize::new(0);
    struct Queued;
    impl Drop for Queued {
        fn drop(&mut self) {
            QUEUE.fetch_sub(1, Ordering::Relaxed);
        }
    }
    let readers = READERS.get_or_init(|| Arc::new(Semaphore::new(2))).clone();
    match readers.clone().try_acquire_owned() {
        Ok(permit) => return Ok(permit),
        Err(TryAcquireError::Closed) => return Err(INTERNAL),
        Err(TryAcquireError::NoPermits) => {}
    }
    let _queued = if internal {
        None
    } else {
        QUEUE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < 32).then_some(count + 1)
            })
            .map_err(|_| QUEUE_FULL)?;
        Some(Queued)
    };
    readers.acquire_owned().await.map_err(|_| INTERNAL)
}

fn valid_id(id: &str) -> bool {
    id.ends_with(".json") && id != ".json" && !id.contains(['\\', '/', '\0'])
}

#[cfg(unix)]
fn identity(metadata: &Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

#[cfg(not(unix))]
fn identity(metadata: &Metadata) -> (u64, u64) {
    use std::time::UNIX_EPOCH;
    let created = metadata
        .created()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok());
    (0, created.map_or(0, |time| time.as_nanos() as u64))
}

#[cfg(unix)]
pub(crate) fn stamp(metadata: &Metadata) -> String {
    use std::os::unix::fs::MetadataExt;
    let (dev, ino) = identity(metadata);
    let mtime = i128::from(metadata.mtime()) * 1_000_000_000 + i128::from(metadata.mtime_nsec());
    let ctime = i128::from(metadata.ctime()) * 1_000_000_000 + i128::from(metadata.ctime_nsec());
    format!("{dev}:{ino}:{}:{mtime}:{ctime}", metadata.len())
}

#[cfg(not(unix))]
pub(crate) fn stamp(metadata: &Metadata) -> String {
    use std::time::UNIX_EPOCH;
    let (dev, ino) = identity(metadata);
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |time| time.as_nanos());
    format!("{dev}:{ino}:{}:{mtime}:{ino}", metadata.len())
}

#[derive(Clone)]
struct Directory {
    root: PathBuf,
    identity: (u64, u64),
    relative: PathBuf,
}

fn private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    let result = {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    };
    #[cfg(not(unix))]
    let result = fs::create_dir(path);
    match result {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

impl Directory {
    fn open(root: PathBuf, relative: PathBuf, create: bool) -> Result<Self> {
        let directory = Self {
            identity: identity(&fs::symlink_metadata(&root)?),
            root,
            relative,
        };
        directory.prepare(create)?;
        Ok(directory)
    }

    fn prepare(&self, create: bool) -> Result<PathBuf> {
        let root = fs::symlink_metadata(&self.root)?;
        if !root.is_dir() || identity(&root) != self.identity {
            return Err(UNSAFE_DIRECTORY);
        }
        let mut path = self.root.clone();
        for component in self.relative.components() {
            path.push(component);
            if create {
                private_dir(&path)?;
            }
            if !fs::symlink_metadata(&path)?.is_dir() {
                return Err(UNSAFE_DIRECTORY);
            }
        }
        Ok(path)
    }

    fn validate(&self) -> Result<PathBuf> {
        self.prepare(false)
    }

    fn revision(&self, id: &str) -> Result<Option<String>> {
        let directory = self.validate()?;
        match fs::symlink_metadata(directory.join(id)) {
            Ok(metadata) if metadata.is_file() => Ok(Some(stamp(&metadata))),
            Ok(_) => Err(UNSAFE_FILE),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn read(&self, id: &str) -> Result<Option<(String, String)>> {
        let Some(expected) = self.revision(id)? else {
            return Ok(None);
        };
        let directory = self.validate()?;
        let mut file = match File::open(directory.join(id)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let before = file.metadata()?;
        if !before.is_file()
            || stamp(&before) != expected
            || self.revision(id)?.as_ref() != Some(&expected)
        {
            return Err(CHANGED);
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        if stamp(&file.metadata()?) != expected || self.revision(id)?.as_ref() != Some(&expected) {
            return Err(CHANGED);
        }
        Ok(Some((
            String::from_utf8_lossy(&bytes).into_owned(),
            expected,
        )))
    }

    fn remove(&self, id: &str) -> Result<()> {
        match fs::remove_file(self.validate()?.join(id)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn write(&self, id: &str, value: &impl Serialize) -> Result<usize> {
        use std::io::Write;
        let path = self.validate()?.join(id);
        let mut file = tempfile::NamedTempFile::new_in(self.validate()?)?;
        let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
        file.write_all(&bytes)?;
        self.validate()?;
        file.persist(path).map_err(|error| error.error)?;
        Ok(bytes.len())
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct Row {
    id: String,
    revision: String,
    #[serde(flatten)]
    result: RowResult,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum RowResult {
    Ready { bytes: usize },
    Invalid { code: String },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    version: u32,
    projection_revision: String,
    collection: String,
    generation: String,
    last_build: Value,
    records: Vec<Row>,
}

#[derive(Deserialize, Serialize)]
struct Cursor {
    generation: String,
    snapshot: String,
    offset: usize,
    limit: usize,
}

impl Cursor {
    fn decode(text: &str, limit: usize) -> Result<Self> {
        let text = text.split('=').next().unwrap_or_default();
        let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(text.replace('+', "-").replace('/', "_"))
            .map_err(|_| INVALID_CURSOR)?;
        let value: Value = serde_json::from_slice(&decoded).map_err(|_| INVALID_CURSOR)?;
        if value.is_null() {
            return Err(INTERNAL);
        }
        let fields = value.as_object().ok_or(INVALID_CURSOR)?;
        if fields.get("limit").and_then(Value::as_f64) != Some(limit as f64) {
            return Err(INVALID_CURSOR);
        }
        let offset = fields
            .get("offset")
            .and_then(Value::as_f64)
            .filter(|n| *n >= 0.0 && *n <= 9_007_199_254_740_991.0 && n.fract() == 0.0)
            .ok_or(INVALID_CURSOR)? as usize;
        Ok(Self {
            generation: value["generation"].as_str().unwrap_or_default().to_owned(),
            snapshot: value["snapshot"].as_str().unwrap_or_default().to_owned(),
            offset,
            limit,
        })
    }
}

type Metrics = (usize, usize);
fn metrics((reads, bytes): Metrics) -> Value {
    json!({ "bodyReads": reads, "bodyBytes": bytes })
}

enum Phase {
    Idle,
    Building { total: usize },
    Ready,
    Error { code: &'static str },
}

struct State {
    phase: Phase,
    rows: BTreeMap<String, Row>,
    generation: String,
    snapshots: VecDeque<(String, Arc<Vec<Row>>)>,
    metrics: Metrics,
    last_build: Value,
}

impl State {
    fn status(&self, invalidation_mode: &str) -> Value {
        let (state, total, error) = match self.phase {
            Phase::Idle => ("idle", self.rows.len(), Value::Null),
            Phase::Building { total } => ("building", total, Value::Null),
            Phase::Ready => ("ready", self.rows.len(), Value::Null),
            Phase::Error { code } => (
                "error",
                self.rows.len(),
                json!({ "code": code, "message": code }),
            ),
        };
        let failed = self
            .rows
            .values()
            .filter(|row| matches!(row.result, RowResult::Invalid { .. }))
            .count();
        json!({
            "state": state,
            "generation": self.generation,
            "progress": { "done": self.rows.len(), "total": total, "failed": failed },
            "error": error,
            "metrics": metrics(self.metrics),
            "lastBuild": self.last_build,
            "invalidationMode": invalidation_mode,
        })
    }
}

struct WatchHints {
    changed: BTreeSet<String>,
    directory_revision: Option<String>,
    dirty: bool,
    failed: bool,
}

impl WatchHints {
    fn start(directory: &Path) -> (Arc<Mutex<Self>>, Option<RecommendedWatcher>) {
        let hints = Arc::new(Mutex::new(Self {
            changed: BTreeSet::new(),
            directory_revision: None,
            dirty: true,
            failed: false,
        }));
        let watched = directory.to_owned();
        let state = hints.clone();
        let watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            let mut hints = state.lock().unwrap();
            match result {
                Ok(event) if !event.kind.is_access() => hints.record(event, &watched),
                Ok(_) => {}
                Err(_) => {
                    hints.failed = true;
                    hints.changed.clear();
                }
            }
        })
        .and_then(|mut watcher| {
            watcher.watch(directory, RecursiveMode::NonRecursive)?;
            Ok(watcher)
        });
        let watcher = match watcher {
            Ok(watcher) => Some(watcher),
            Err(_) => {
                hints.lock().unwrap().failed = true;
                None
            }
        };
        (hints, watcher)
    }

    fn record(&mut self, event: Event, directory: &Path) {
        if self.dirty || self.failed {
            return;
        }
        if event.need_rescan() || event.paths.is_empty() {
            self.dirty = true;
        }
        for path in event.paths {
            if path == directory && matches!(event.kind, notify::EventKind::Remove(_)) {
                self.failed = true;
            }
            if let Some(id) = path
                .file_name()
                .and_then(|name| name.to_str())
                .filter(|id| path.parent() == Some(directory) && valid_id(id))
            {
                self.changed.insert(id.to_owned());
            } else {
                self.dirty = true;
            }
        }
        if self.dirty || self.failed || self.changed.len() > MAX_WATCH_HINTS {
            self.dirty = true;
            self.changed.clear();
        }
    }
}

struct Catalog {
    collection: Collection,
    source: Directory,
    cache: Directory,
    state: Mutex<State>,
    reconcile: Mutex<()>,
    watch_hints: Arc<Mutex<WatchHints>>,
    _watcher: Option<RecommendedWatcher>,
}

fn sidecar(id: &str) -> String {
    format!("{}.json", storage::sha256_hex(id.as_bytes()))
}

impl Catalog {
    fn open(collection: Collection, user: &Path, cache: &Path) -> Result<Arc<Self>> {
        type Catalogs = HashMap<(PathBuf, PathBuf, &'static str), Arc<Catalog>>;
        static CATALOGS: OnceLock<Mutex<Catalogs>> = OnceLock::new();
        let user = user.canonicalize()?;
        fs::create_dir_all(cache.parent().ok_or(INTERNAL)?)?;
        private_dir(cache)?;
        let cache_stat = fs::symlink_metadata(cache)?;
        let cache = cache.canonicalize()?;
        if !cache_stat.is_dir() || cache.starts_with(&user) {
            return Err(CatalogError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "UNSAFE_ENTITY_CACHE_ROOT",
            ));
        }
        let key = (user.clone(), cache.clone(), collection.name);
        let mut catalogs = CATALOGS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap();
        if let Some(catalog) = catalogs.get(&key) {
            return Ok(catalog.clone());
        }
        let user_key = storage::sha256_hex(user.as_os_str().as_encoded_bytes());
        let cache = Directory::open(cache, PathBuf::from(user_key).join(collection.name), true)?;
        let source = Directory::open(user, PathBuf::from(collection.directory), false)?;
        let (watch_hints, watcher) = WatchHints::start(&source.validate()?);
        let mut state = State {
            phase: Phase::Idle,
            rows: BTreeMap::new(),
            generation: Uuid::new_v4().to_string(),
            snapshots: VecDeque::new(),
            metrics: (0, 0),
            last_build: Value::Null,
        };
        if let Some((text, _)) = cache.read("manifest.json")?
            && let Ok(manifest) = serde_json::from_str::<Manifest>(&text)
            && manifest.version == INDEX_VERSION
            && manifest.projection_revision == collection.projection_revision()
            && manifest.collection == collection.name
        {
            state.generation = manifest.generation;
            state.last_build = manifest.last_build;
            state.rows = manifest
                .records
                .into_iter()
                .filter(|row| valid_id(&row.id))
                .map(|row| (row.id.clone(), row))
                .collect();
        }
        let catalog = Arc::new(Self {
            collection,
            source,
            cache,
            state: Mutex::new(state),
            reconcile: Mutex::new(()),
            watch_hints,
            _watcher: watcher,
        });
        catalogs.insert(key, catalog.clone());
        Ok(catalog)
    }

    fn read_body(&self, id: &str) -> Result<(String, String)> {
        let (text, revision) = self.source.read(id)?.ok_or(NOT_FOUND)?;
        let mut state = self.state.lock().unwrap();
        state.metrics.0 += 1;
        state.metrics.1 += text.len();
        Ok((text, revision))
    }

    fn persist(&self, state: &mut State) -> Result<()> {
        let manifest = Manifest {
            version: INDEX_VERSION,
            projection_revision: self.collection.projection_revision().to_owned(),
            collection: self.collection.name.to_owned(),
            generation: Uuid::new_v4().to_string(),
            last_build: state.last_build.clone(),
            records: state.rows.values().cloned().collect(),
        };
        self.cache.write("manifest.json", &manifest)?;
        state.generation = manifest.generation;
        state.snapshots.clear();
        Ok(())
    }

    fn status(&self, state: &State) -> Value {
        let mode = if self.watch_hints.lock().unwrap().failed {
            "full-scan"
        } else {
            "watch-hints"
        };
        state.status(mode)
    }

    async fn refresh(self: &Arc<Self>, full: bool) -> Result<()> {
        let catalog = self.clone();
        let runtime = tokio::runtime::Handle::current();
        blocking(move || {
            if let Some(pending) = catalog.scan(full)? {
                runtime.spawn(async move {
                    if let Err(error) = catalog.clone().build(pending).await {
                        eprintln!("Settings catalog build: {}", error.1);
                        catalog.state.lock().unwrap().phase = Phase::Error { code: error.1 };
                    }
                });
            }
            Ok(())
        })
        .await
    }

    fn scan(&self, full: bool) -> Result<Option<Vec<(String, String)>>> {
        let _reconcile = self.reconcile.lock().unwrap();
        self.cache.validate()?;
        let directory = self.source.validate()?;
        {
            let state = self.state.lock().unwrap();
            if matches!(state.phase, Phase::Building { .. })
                || (!full && matches!(state.phase, Phase::Error { .. }))
            {
                return Ok(None);
            }
        }
        let directory_revision = stamp(&fs::symlink_metadata(&directory)?);
        let ids = {
            let mut hints = self.watch_hints.lock().unwrap();
            let full = full
                || hints.dirty
                || hints.failed
                || hints.directory_revision.as_ref() != Some(&directory_revision);
            let changed = std::mem::take(&mut hints.changed);
            hints.dirty = false;
            hints.directory_revision = Some(directory_revision);
            (!full).then_some(changed)
        };
        let result = self.reconcile_inventory(&directory, ids);
        if result.is_err() {
            self.watch_hints.lock().unwrap().dirty = true;
        }
        result
    }

    fn reconcile_inventory(
        &self,
        directory: &Path,
        hints: Option<BTreeSet<String>>,
    ) -> Result<Option<Vec<(String, String)>>> {
        let mut inventory = BTreeMap::new();
        if let Some(ids) = &hints {
            for id in ids {
                if let Some(revision) = self.source.revision(id)? {
                    inventory.insert(id.clone(), revision);
                }
            }
        } else {
            for entry in fs::read_dir(directory)? {
                let Ok(id) = entry?.file_name().into_string() else {
                    continue;
                };
                if valid_id(&id)
                    && let Some(revision) = self.source.revision(&id)?
                {
                    inventory.insert(id, revision);
                }
            }
        }
        let mut state = self.state.lock().unwrap();
        let removed: Vec<_> = state
            .rows
            .keys()
            .filter(|id| {
                hints.as_ref().is_none_or(|ids| ids.contains(*id)) && !inventory.contains_key(*id)
            })
            .cloned()
            .collect();
        for id in &removed {
            self.cache.remove(&sidecar(id))?;
            state.rows.remove(id);
        }
        let pending: Vec<_> = inventory
            .into_iter()
            .filter(|(id, revision)| {
                state
                    .rows
                    .get(id)
                    .is_none_or(|row| row.revision != *revision)
            })
            .collect();
        for (id, _) in &pending {
            state.rows.remove(id);
        }
        if pending.is_empty() {
            if !removed.is_empty() || matches!(state.phase, Phase::Idle | Phase::Error { .. }) {
                self.persist(&mut state)?;
            }
            state.phase = Phase::Ready;
            Ok(None)
        } else {
            state.phase = Phase::Building {
                total: state.rows.len() + pending.len(),
            };
            state.snapshots.clear();
            Ok(Some(pending))
        }
    }

    async fn build(self: Arc<Self>, pending: Vec<(String, String)>) -> Result<()> {
        let started = Instant::now();
        let before = self.state.lock().unwrap().metrics;
        for (id, revision) in pending {
            let permit = read_permit(true).await?;
            let catalog = self.clone();
            blocking(move || {
                let _permit = permit;
                catalog.index(id, revision)
            })
            .await?;
        }
        blocking(move || {
            let mut state = self.state.lock().unwrap();
            let (reads, bytes) = state.metrics;
            state.last_build = json!({
                "durationMs": started.elapsed().as_secs_f64() * 1000.0,
                "bodyReads": reads - before.0,
                "bodyBytes": bytes - before.1,
            });
            self.persist(&mut state)?;
            state.phase = Phase::Ready;
            Ok(())
        })
        .await
    }

    fn index(&self, id: String, revision: String) -> Result<()> {
        let (text, current) = match self.read_body(&id) {
            Ok(value) => value,
            Err(error) if matches!(error.1, "ENTITY_NOT_FOUND" | "ENTITY_CHANGED") => return Ok(()),
            Err(error) => return Err(error),
        };
        if current != revision {
            return Ok(());
        }
        let descriptor = serde_json::from_str::<Value>(&text)
            .map_err(|_| "INVALID_JSON")
            .and_then(|value| self.collection.descriptor(&id, &revision, &value));
        if self.source.revision(&id)?.as_ref() != Some(&revision) {
            return Ok(());
        }
        let result = match descriptor {
            Ok(descriptor) => RowResult::Ready {
                bytes: self.cache.write(&sidecar(&id), &descriptor)?,
            },
            Err(code) => {
                self.cache.remove(&sidecar(&id))?;
                RowResult::Invalid {
                    code: code.to_owned(),
                }
            }
        };
        self.state.lock().unwrap().rows.insert(
            id.clone(),
            Row {
                id,
                revision,
                result,
            },
        );
        Ok(())
    }

    fn page(&self, limit: usize, cursor: Option<Cursor>) -> Result<(StatusCode, Value)> {
        let (mut cursor, rows, failed) = {
            let mut state = self.state.lock().unwrap();
            if let Some(token) = &cursor
                && (token.generation != state.generation || !matches!(state.phase, Phase::Ready))
            {
                return Err(STALE_PAGE);
            }
            match state.phase {
                Phase::Building { .. } => return Ok((StatusCode::ACCEPTED, self.status(&state))),
                Phase::Error { .. } => {
                    return Ok((StatusCode::INTERNAL_SERVER_ERROR, self.status(&state)));
                }
                Phase::Idle | Phase::Ready => {}
            }
            let (cursor, rows) = if let Some(cursor) = cursor {
                let rows = state
                    .snapshots
                    .iter()
                    .find(|(key, _)| *key == cursor.snapshot)
                    .map(|(_, rows)| rows.clone())
                    .ok_or(STALE_PAGE)?;
                (cursor, rows)
            } else {
                let mut rows: Vec<_> = state
                    .rows
                    .values()
                    .filter(|row| matches!(row.result, RowResult::Ready { .. }))
                    .cloned()
                    .collect();
                if self.collection.raw {
                    rows.sort_by(|left, right| js_locale::compare(&left.id, &right.id));
                } else {
                    rows.sort_by(|left, right| left.id.encode_utf16().cmp(right.id.encode_utf16()));
                }
                let rows = Arc::new(rows);
                let cursor = Cursor {
                    generation: state.generation.clone(),
                    snapshot: Uuid::new_v4().to_string(),
                    offset: 0,
                    limit,
                };
                state
                    .snapshots
                    .push_back((cursor.snapshot.clone(), rows.clone()));
                if state.snapshots.len() > MAX_SNAPSHOTS {
                    state.snapshots.pop_front();
                }
                (cursor, rows)
            };
            let failed: Vec<_> = state
                .rows
                .values()
                .filter_map(|row| match &row.result {
                    RowResult::Invalid { code } => Some(json!({ "id": row.id, "code": code })),
                    RowResult::Ready { .. } => None,
                })
                .collect();
            (cursor, rows, failed)
        };
        let mut items = Vec::new();
        let mut bytes = 0;
        for row in rows.iter().skip(cursor.offset).take(limit) {
            let RowResult::Ready { bytes: size } = row.result else {
                return Err(INTERNAL);
            };
            if !items.is_empty() && bytes + size > PAGE_BYTES {
                break;
            }
            if self.source.revision(&row.id)?.as_ref() != Some(&row.revision) {
                return Err(STALE_PAGE);
            }
            let (text, _) = self.cache.read(&sidecar(&row.id))?.ok_or(INTERNAL)?;
            let item: Value = serde_json::from_str(&text).map_err(|_| INTERNAL)?;
            if item["id"] != row.id
                || item["revision"] != row.revision
                || self.source.revision(&row.id)?.as_ref() != Some(&row.revision)
            {
                return Err(STALE_PAGE);
            }
            items.push(item);
            cursor.offset += 1;
            bytes += size;
        }
        if self.state.lock().unwrap().generation != cursor.generation {
            return Err(STALE_PAGE);
        }
        let next = (cursor.offset < rows.len()).then(|| {
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&cursor).expect("cursor is serializable"))
        });
        Ok((
            StatusCode::OK,
            json!({
                "generation": cursor.generation,
                "total": rows.len(),
                "items": items,
                "nextCursor": next,
                "failed": failed,
            }),
        ))
    }
}

fn property(value: &Value, key: &str, default: Value) -> Value {
    value.get(key).cloned().unwrap_or(default)
}

fn coalesce(value: &Value, key: &str, default: Value) -> Value {
    value
        .get(key)
        .filter(|value| !value.is_null())
        .cloned()
        .unwrap_or(default)
}

fn quick_reply_metadata(value: &Value) -> Option<Value> {
    let name = value["name"].as_str().filter(|name| !name.is_empty())?;
    let legacy = value["version"].as_f64() != Some(2.0);
    let entries = value[if legacy { "quickReplySlots" } else { "qrList" }].as_array()?;
    let mut replies = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let entry_obj = entry.as_object()?;
        let context_key = if legacy { "contextMenu" } else { "contextList" };
        let mut contexts = Vec::new();
        if let Some(list) = entry_obj.get(context_key).filter(|value| !value.is_null()) {
            for context in list.as_array()? {
                let context = context.as_object()?;
                let mut item = serde_json::Map::new();
                for (key, old) in [("set", "preset"), ("isChained", "chain")] {
                    if let Some(value) = context.get(if legacy { old } else { key }) {
                        item.insert(key.to_owned(), value.clone());
                    }
                }
                contexts.push(item);
            }
        }
        let mut reply = json!({
            "label": if legacy { coalesce(entry, "label", json!("")) } else { property(entry, "label", json!("")) },
            "showLabel": if legacy { json!(false) } else { property(entry, "showLabel", json!(false)) },
            "title": if legacy { coalesce(entry, "title", json!("")) } else { property(entry, "title", json!("")) },
            "preventAutoExecute": if legacy { json!(true) } else { property(entry, "preventAutoExecute", json!(true)) },
            "isHidden": if legacy { coalesce(entry, "hidden", json!(false)) } else { property(entry, "isHidden", json!(false)) },
            "automationId": if legacy { coalesce(entry, "automationId", json!("")) } else { property(entry, "automationId", json!("")) },
            "contextList": contexts,
        });
        if legacy {
            reply["id"] = json!(index + 1);
        } else {
            for key in ["id", "icon"] {
                if let Some(value) = entry.get(key) {
                    reply[key] = value.clone();
                }
            }
        }
        for (key, old) in [
            ("executeOnStartup", "autoExecute_appStartup"),
            ("executeOnUser", "autoExecute_userMessage"),
            ("executeOnAi", "autoExecute_botMessage"),
            ("executeOnChatChange", "autoExecute_chatLoad"),
            ("executeOnGroupMemberDraft", "autoExecute_groupMemberDraft"),
            ("executeOnNewChat", "autoExecute_newChat"),
            ("executeBeforeGeneration", "autoExecute_beforeGeneration"),
        ] {
            reply[key] = if legacy {
                coalesce(entry, old, json!(false))
            } else {
                property(entry, key, json!(false))
            };
        }
        replies.push(reply);
    }
    Some(json!({
        "version": 1,
        "sourceVersion": value["version"],
        "scope": property(value, "scope", json!("global")),
        "disableSend": if legacy { coalesce(value, "quickActionEnabled", json!(false)) } else { property(value, "disableSend", json!(false)) },
        "placeBeforeInput": if legacy { coalesce(value, "placeBeforeInputEnabled", json!(false)) } else { property(value, "placeBeforeInput", json!(false)) },
        "injectInput": if legacy { coalesce(value, "AutoInputInject", json!(false)) } else { property(value, "injectInput", json!(false)) },
        "color": property(value, "color", json!("transparent")),
        "onlyBorderColor": property(value, "onlyBorderColor", json!(false)),
        "idIndex": property(value, "idIndex", json!(0)),
        "qrList": replies,
        "nativeSaveId": storage::sanitize_filename(&format!("{name}.json")),
    }))
}
