//! Session and workspace operations shared by protocol adapters.
pub mod delegations;
pub use crate::run_timing::RunTimingsQuery;
mod message_queries;
mod tool_program_access;
mod tool_program_branch;
pub mod tool_program_events;
pub mod tool_program_live;
pub use tool_program_live::{child_subscription, child_subscription_for_host};
pub mod tool_program_queries;
pub mod tool_program_snapshot;
pub use tool_program_queries::{
    child_body, child_body_for_host, child_phases, child_phases_for_host, child_summaries,
    child_summaries_for_host,
};
pub use tool_program_snapshot::{
    child_snapshot, child_snapshot_for_host, ChildSnapshot, ChildSnapshotQuery,
};
mod preview;
mod resources;
pub use preview::session_preview;
mod retirement;
#[cfg(test)]
#[path = "service_retirement_tests.rs"]
mod service_retirement_tests;
mod title;
use crate::{
    host::{ExitConfirmation, HostSession, TurnEndObservation},
    projects::Projects,
    protocol::{self, ApiCommand},
    registry::{Registry, RegistryEntry},
    reply::{IntoReply, ReplyKind, ServiceReply, ServiceResult},
    workspace::{self, Project},
};
use futures_util::{stream, StreamExt};
pub use message_queries::{
    message_summaries, message_window, MessageSummary, MessageSummaryPage, MessageSummaryQuery,
    MessageWindowPage, MessageWindowQuery,
};
pub use resources::ResourceProjectFence;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::{
    process::Command,
    sync::{Mutex, RwLock},
};

const PROJECT_WORKTREE_CONCURRENCY: usize = 8;
const SERVICE_SHUTTING_DOWN: &str = "service shutting down";

fn session_start_unavailable() -> (ReplyKind, Value) {
    (
        ReplyKind::Unavailable,
        json!({"error":SERVICE_SHUTTING_DOWN}),
    )
}

/// Query persisted native run elapsed metadata without starting a native child.
/// A conflict invalidates the client's accumulated timings and cursor.
pub async fn run_timings(state: &Service, id: String, query: RunTimingsQuery) -> ServiceReply {
    // Neither waiting for reader capacity nor scanning the transcript should
    // block lifecycle changes to other sessions.
    let permit = match state.run_timing_workers.clone().acquire_owned().await {
        Ok(permit) => permit,
        Err(_) => {
            return (
                ReplyKind::Unavailable,
                json!({"error":"timing reader closed"}),
            )
                .into_reply()
        }
    };
    let lifecycle = state.session_lifecycle.lock().await;
    if state.registry.read().await.deletion(&id).is_some() {
        return retirement::deleting_error().into_reply();
    }
    if uuid::Uuid::parse_str(&id).is_err() {
        return (
            ReplyKind::InvalidInput,
            json!({"error":"session ID must be a UUID"}),
        )
            .into_reply();
    }
    if let Err(error) = query.validate() {
        return error.into_reply();
    }
    let route = match run_timing_route(state, &id).await {
        Ok(route) => route,
        Err(error) => return error.into_reply(),
    };
    drop(lifecycle);

    let cache = state.run_timing_cache.clone();
    let project = route.project_root.clone();
    let configured = route.configured_dir.clone();
    let reader_id = id.clone();
    let result = tokio::task::spawn_blocking(move || {
        // The worker owns its permit through scanning and reply conversion,
        // even when the async request is cancelled.
        let _permit = permit;
        let root = crate::run_timing::session_root(&project, configured)?;
        let mut cache = cache
            .lock()
            .map_err(|_| crate::reply::failure(ReplyKind::Internal, "timing cache poisoned"))?;
        let page = cache.query(&reader_id, &root, &query)?;
        drop(cache);
        serde_json::to_value(page)
            .map_err(|_| crate::reply::failure(ReplyKind::Internal, "timing serialization failed"))
    })
    .await;

    let _lifecycle = state.session_lifecycle.lock().await;
    match run_timing_route(state, &id).await {
        Ok(current) if current == route => {}
        Ok(_) => {
            return crate::reply::failure(
                ReplyKind::Conflict,
                "session timing source changed; retry without a cursor",
            )
            .into_reply();
        }
        Err(error) => return error.into_reply(),
    }
    match result {
        Ok(result) => result.into_reply(),
        Err(_) => (ReplyKind::Internal, json!({"error":"timing reader failed"})).into_reply(),
    }
}

#[derive(PartialEq, Eq)]
struct RunTimingRoute {
    project_id: String,
    project_root: PathBuf,
    configured_dir: Option<PathBuf>,
    created_at: Option<u64>,
    host_epoch: Option<uuid::Uuid>,
}

/// The caller holds the lifecycle lock while capturing or comparing the route.
async fn run_timing_route(state: &Service, id: &str) -> ServiceResult<RunTimingRoute> {
    let (project_id, configured_dir, created_at, host_epoch) = {
        let sessions = state.sessions.read().await;
        let registry = state.registry.read().await;
        if registry.deletion(id).is_some() {
            return Err(retirement::deleting_error());
        }
        let entry = registry.get(id);
        let host = sessions.get(id);
        if entry.is_none() && host.is_none() {
            return Err(crate::reply::failure(
                ReplyKind::NotFound,
                "unknown session",
            ));
        }
        let project_id = entry
            .and_then(|entry| entry.project_id.as_deref())
            .unwrap_or(&state.default_project_id)
            .to_owned();
        let configured_dir = host
            .and_then(|host| host.area_session_dir())
            .or_else(|| state.config.session_dir.clone());
        // Standalone hosts may restart while their durable transcript stays
        // the same. Attached Areas and live-only sessions depend on the host.
        let host_epoch = host
            .filter(|host| entry.is_none() || host.is_shared_area())
            .map(|host| host.event_epoch());
        (
            project_id,
            configured_dir,
            entry.map(|entry| entry.created_at),
            host_epoch,
        )
    };
    let project = remembered_project(state, &project_id)
        .await
        .map_err(|error| crate::reply::failure(ReplyKind::Unavailable, &error))?;
    Ok(RunTimingRoute {
        project_id,
        project_root: project.root,
        configured_dir,
        created_at,
        host_epoch,
    })
}

#[derive(Clone)]
pub struct BackendConfig {
    pub project: PathBuf,
    /// Additional workspace roots explicitly made available to clients.
    pub projects: Vec<PathBuf>,
    pub projects_root: Option<PathBuf>,
    pub rpi_bin: PathBuf,
    /// Optional `--session-dir` forwarded to the native host.
    pub session_dir: Option<PathBuf>,
    /// Where the bridge remembers session ids across restarts.
    pub registry: PathBuf,
    /// Ask a bounded native child for a short session name at each naming
    /// anchor. The prompt-derived placeholder is written either way, and this
    /// is on by default: every name is one bounded model call, and the browser
    /// Settings panel reports and retunes it live. `--no-auto-name` / a false
    /// `autoName` disable it again.
    pub auto_names: bool,
    /// Optional naming-model override (`provider`, `model`) used by the naming
    /// child instead of the session's own binding. `None` follows the session
    /// model, which is the default.
    pub naming_model: Option<(String, String)>,
    /// Test/adapter seam for the naming call. `None` uses one `rpi --print`
    /// child per anchor. Retained even when `auto_names` is false so a caller
    /// can build the config uniformly and decide once.
    pub title_generator: Option<Arc<dyn crate::naming::TitleGenerator>>,
}

impl std::fmt::Debug for BackendConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The naming generator is a trait object; its presence is the only
        // useful part of it in a diagnostic.
        f.debug_struct("BackendConfig")
            .field("project", &self.project)
            .field("projects", &self.projects)
            .field("projects_root", &self.projects_root)
            .field("rpi_bin", &self.rpi_bin)
            .field("session_dir", &self.session_dir)
            .field("registry", &self.registry)
            .field("auto_names", &self.auto_names)
            .field("naming_model", &self.naming_model)
            .field("custom_title_generator", &self.title_generator.is_some())
            .finish()
    }
}

impl Default for BackendConfig {
    fn default() -> Self {
        Self {
            project: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            projects: Vec::new(),
            projects_root: None,
            rpi_bin: PathBuf::from("rpi"),
            session_dir: None,
            registry: crate::registry::default_path(),
            auto_names: true,
            naming_model: None,
            title_generator: None,
        }
    }
}

struct TurnEndWatcher {
    session_id: String,
    observations: tokio::sync::watch::Receiver<TurnEndObservation>,
}

#[derive(Clone)]
pub struct Service {
    pub config: BackendConfig,
    local_host_socket: Option<PathBuf>,
    projects: Arc<RwLock<Projects>>,
    project_worktree_workers: Arc<tokio::sync::Semaphore>,
    project_creation: Arc<Mutex<()>>,
    default_project_id: String,
    sessions: Arc<RwLock<HashMap<String, Arc<HostSession>>>>,
    /// Monotonic Web/API activity used only for optional idle host retirement.
    /// Native transcript timestamps remain the source of truth for history.
    session_activity: Arc<RwLock<HashMap<String, Instant>>>,
    session_lifecycle: Arc<Mutex<()>>,
    registry: Arc<RwLock<Registry>>,
    /// Live host instances with a settlement watcher already attached. A
    /// reopened session uses a new host and must get its own watcher.
    turn_end_watchers: Arc<std::sync::Mutex<HashMap<usize, TurnEndWatcher>>>,
    /// Weak handle to this service so watcher tasks can reach it without
    /// keeping the session map alive. Set once, right after construction.
    owner: std::sync::OnceLock<std::sync::Weak<Service>>,
    run_timing_cache: Arc<std::sync::Mutex<crate::run_timing::RunTimingCache>>,
    run_timing_workers: Arc<tokio::sync::Semaphore>,
    resource_workers: Arc<tokio::sync::Semaphore>,
    preview_workers: Arc<tokio::sync::Semaphore>,
    preview_support: Arc<preview::PreviewSupport>,
    retirement_workers: Arc<tokio::sync::Semaphore>,
    closing: Arc<std::sync::atomic::AtomicBool>,
    resource_storage_failed: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    /// Native host version, probed once from `<rpi_bin> --version`.
    host_version: Arc<OnceLock<tokio::sync::watch::Receiver<Option<String>>>>,
    /// Model-backed name source, materialized once or when the settings
    /// panel enables naming on a service that started with it off.
    title_generator: Arc<std::sync::Mutex<Option<Arc<dyn crate::naming::TitleGenerator>>>>,
    /// Whether naming is currently on, per the settings panel / startup config.
    naming_enabled: Arc<std::sync::atomic::AtomicBool>,
    /// Naming-model override (`provider`, `model`); `None` follows the session.
    naming_model_override: Arc<tokio::sync::RwLock<Option<(String, String)>>>,
    /// At most two naming children at once.
    title_workers: Arc<tokio::sync::Semaphore>,
    title_stop: tokio::sync::watch::Sender<bool>,
    title_tasks: Arc<Mutex<tokio::task::JoinSet<()>>>,
    /// One naming job per live session and native host epoch.
    title_in_flight: Arc<std::sync::Mutex<std::collections::HashSet<title::TitleJobKey>>>,
}
impl Service {
    pub fn new(
        config: BackendConfig,
    ) -> Result<Arc<Self>, Box<dyn std::error::Error + Send + Sync>> {
        Self::build(config, None)
    }

    /// Use one prestarted local Host for all native sessions owned by this service.
    pub async fn with_local_host_socket(
        config: BackendConfig,
        socket: PathBuf,
    ) -> Result<Arc<Self>, Box<dyn std::error::Error + Send + Sync>> {
        #[cfg(unix)]
        {
            if !config
                .session_dir
                .as_deref()
                .is_some_and(std::path::Path::is_absolute)
            {
                return Err("local Host socket requires an explicit absolute sessionDir".into());
            }
            // A connection without an opening frame allocates no native session.
            crate::host::local_socket::connect(&socket).await?;
            Self::build(config, Some(socket))
        }
        #[cfg(not(unix))]
        {
            let _ = (config, socket);
            Err("local Host socket requires Unix-domain sockets".into())
        }
    }

    /// Build a service that already owns a local Host socket.
    ///
    /// Retirement fixtures pick their socket path after construction, and
    /// `Arc::get_mut` cannot rewrite it once the service holds a `Weak` to
    /// itself, so they build the final shape directly instead.
    #[cfg(test)]
    pub(crate) fn new_with_local_host_socket_for_test(
        config: BackendConfig,
        socket: PathBuf,
    ) -> Result<Arc<Self>, Box<dyn std::error::Error + Send + Sync>> {
        Self::build(config, Some(socket))
    }

    fn build(
        config: BackendConfig,
        local_host_socket: Option<PathBuf>,
    ) -> Result<Arc<Self>, Box<dyn std::error::Error + Send + Sync>> {
        let mut projects = vec![Project::new(&config.project)?];
        for path in &config.projects {
            let project = Project::new(path)?;
            if !projects.iter().any(|p| p.id == project.id) {
                projects.push(project);
            }
        }
        let default_project_id = projects[0].id.clone();
        let root = config.projects_root.clone().unwrap_or_else(|| {
            config
                .registry
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .join("projects")
        });
        let projects = Projects::load_for_registry(projects, root, &config.registry)?;
        let registry = Registry::load(config.registry.clone())?;
        let title_generator = Arc::new(std::sync::Mutex::new(title::generator_for(&config)));
        let naming_enabled = Arc::new(std::sync::atomic::AtomicBool::new(config.auto_names));
        let naming_model_override = Arc::new(tokio::sync::RwLock::new(config.naming_model.clone()));
        let service = Arc::new(Self {
            config,
            local_host_socket,
            projects: Arc::new(RwLock::new(projects)),
            project_worktree_workers: Arc::new(tokio::sync::Semaphore::new(
                PROJECT_WORKTREE_CONCURRENCY,
            )),
            project_creation: Arc::new(Mutex::new(())),
            default_project_id,
            sessions: Arc::new(RwLock::new(HashMap::new())),
            session_activity: Arc::new(RwLock::new(HashMap::new())),
            session_lifecycle: Arc::new(Mutex::new(())),
            registry: Arc::new(RwLock::new(registry)),
            turn_end_watchers: Arc::new(std::sync::Mutex::new(HashMap::new())),
            owner: std::sync::OnceLock::new(),
            run_timing_cache: Arc::new(std::sync::Mutex::new(Default::default())),
            run_timing_workers: Arc::new(tokio::sync::Semaphore::new(2)),
            resource_workers: Arc::new(tokio::sync::Semaphore::new(2)),
            preview_workers: Arc::new(tokio::sync::Semaphore::new(2)),
            preview_support: Arc::new(preview::PreviewSupport::default()),
            retirement_workers: Arc::new(tokio::sync::Semaphore::new(16)),
            closing: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            resource_storage_failed: Arc::new(std::sync::Mutex::new(
                std::collections::HashSet::new(),
            )),
            host_version: Arc::new(OnceLock::new()),
            title_generator,
            naming_enabled,
            naming_model_override,
            title_workers: Arc::new(tokio::sync::Semaphore::new(2)),
            title_stop: tokio::sync::watch::channel(false).0,
            title_tasks: Arc::new(Mutex::new(tokio::task::JoinSet::new())),
            title_in_flight: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        });
        let _ = service.owner.set(Arc::downgrade(&service));
        Ok(service)
    }
    async fn start_native_session(
        &self,
        options: crate::host::SessionOptions,
        fork_cut: Option<&str>,
        reopening: bool,
    ) -> Result<Arc<HostSession>, String> {
        if let Some(socket) = &self.local_host_socket {
            #[cfg(unix)]
            return HostSession::connect_local_socket(options, fork_cut, socket).await;
            #[cfg(not(unix))]
            {
                let _ = socket;
                return Err("local Host socket requires Unix-domain sockets".into());
            }
        }
        if reopening {
            HostSession::reopen_options(options).await
        } else {
            HostSession::spawn_options_with_fork_cut(options, fork_cut).await
        }
    }

    /// The native host's own version.
    ///
    /// The RPC `ready` frame carries no version, and a client cannot tell an
    /// old host from an old extension without one, so the configured binary is
    /// probed once per service instance. A missing or failing binary is cached
    /// as `None`, so callers omit the field.
    pub async fn host_version(&self) -> Option<String> {
        let mut probe = self
            .host_version
            .get_or_init(|| {
                let (result, receiver) = tokio::sync::watch::channel(None);
                let bin = self.config.rpi_bin.clone();
                // Publish the receiver immediately. The worker owns the child
                // and its result even if all current callers disconnect.
                tokio::task::spawn_blocking(move || {
                    result.send_replace(probe_host_version(&bin, HOST_VERSION_TIMEOUT));
                });
                receiver
            })
            .clone();
        // The stored receiver retains its initial watch version. A published
        // result, including None, wakes both current and later subscribers.
        let _ = probe.changed().await;
        let result = probe.borrow().clone();
        result
    }

    /// Current naming settings: `(enabled, model_override)`.
    pub async fn naming_settings(&self) -> (bool, Option<(String, String)>) {
        (
            self.naming_enabled
                .load(std::sync::atomic::Ordering::Acquire),
            self.naming_model_override.read().await.clone(),
        )
    }

    /// Apply the naming settings panel's choice live: no restart, no new
    /// sessions, and no queued prompt. Enabling materializes the generator
    /// this service started without (the `rpi --print` child source); disabling
    /// leaves already-queued jobs to their bounded outcome because a silent,
    /// non-blocking name is the contract.
    pub async fn set_naming_settings(
        &self,
        enabled: bool,
        model: Option<(String, String)>,
    ) -> Result<(), String> {
        if !enabled {
            self.naming_enabled
                .store(false, std::sync::atomic::Ordering::Release);
            *self.naming_model_override.write().await = None;
            return Ok(());
        }
        // Materialize the generator inside a plain block so the std mutex guard
        // is provably dead before the first await: holding it across `.await`
        // would make this future non-Send.
        {
            let mut generator = self.title_generator.lock().unwrap();
            if generator.is_none() {
                let mut config = self.config.clone();
                config.auto_names = true;
                *generator = title::generator_for(&config);
            }
        }
        self.naming_enabled
            .store(true, std::sync::atomic::Ordering::Release);
        *self.naming_model_override.write().await = model;
        Ok(())
    }

    /// Join a native area using the same entry point as the terminal. This
    /// service retains only a client to the Session selected by the Host.
    pub async fn attach_host_area(&self, area: &str) -> Result<(), String> {
        let _lifecycle = self.session_lifecycle.lock().await;
        self.attach_host_area_locked(area, None)
            .await
            .map(|_| ())
            .map_err(|(_, error)| error)
    }

    fn is_closing(&self) -> bool {
        self.closing.load(std::sync::atomic::Ordering::Acquire)
    }

    async fn attach_host_area_locked(
        &self,
        area: &str,
        expected: Option<&str>,
    ) -> Result<String, (ReplyKind, String)> {
        let unavailable = || (ReplyKind::Unavailable, SERVICE_SHUTTING_DOWN.into());
        if self.is_closing() {
            return Err(unavailable());
        }
        let session = HostSession::attach_area(
            self.config.rpi_bin.clone(),
            self.config.project.clone(),
            self.config.registry.with_extension("tool-timings"),
            area,
        )
        .await
        .map_err(|error| (ReplyKind::HostUnavailable, error))?;
        let id = session.ready()["sessionId"]
            .as_str()
            .ok_or_else(|| {
                (
                    ReplyKind::HostUnavailable,
                    "native area did not select a Session".into(),
                )
            })?
            .to_owned();
        if expected.is_some_and(|expected| expected != id) {
            session.shutdown().await;
            return Err((
                ReplyKind::HostUnavailable,
                "native area selected another Session".into(),
            ));
        }
        let snapshot = session.snapshot().await;
        let mut registry = self.registry.write().await;
        if self.is_closing() {
            drop(registry);
            session.shutdown().await;
            return Err(unavailable());
        }
        let saved = registry.attach(RegistryEntry {
            session_id: id.clone(),
            project_id: Some(self.default_project_id.clone()),
            title: None,
            title_source: None,
            parent_session_id: None,
            fork_entry_id: None,
            relation: None,
            created_at: snapshot.created_at,
            updated_at: snapshot.updated_at,
            last_turn_ended_at: None,
        });
        drop(registry);
        if let Err(error) = saved {
            session.shutdown().await;
            return Err((ReplyKind::HostUnavailable, error));
        }
        let previous = self
            .sessions
            .write()
            .await
            .insert(id.clone(), session.clone());
        if let Some(previous) = previous {
            previous.shutdown().await;
        }
        self.watch_turn_ends(&id, &session);
        self.touch_session(&id).await;
        Ok(id)
    }

    pub async fn live_session(&self, id: &str) -> Option<Arc<HostSession>> {
        self.sessions.read().await.get(id).cloned()
    }

    /// Persist the host's latest authoritative turn settlement without
    /// retaining the host or consuming its general event stream.
    pub(crate) fn watch_turn_ends(&self, id: &str, session: &Arc<HostSession>) {
        // Keep the allocation identity reserved until the watcher unregisters.
        let identity = Arc::downgrade(session);
        let host_key = identity.as_ptr() as usize;
        let session_id = id.to_owned();
        let mut observations = session.observe_turn_ends();
        {
            let mut watchers = self.turn_end_watchers.lock().expect("turn-end watchers");
            let std::collections::hash_map::Entry::Vacant(entry) = watchers.entry(host_key) else {
                return;
            };
            entry.insert(TurnEndWatcher {
                session_id: session_id.clone(),
                observations: observations.clone(),
            });
        }
        // A compaction entry that already existed when this host was opened is
        // history, not a new anchor. Only entries written after this instant
        // can request a name.
        let attached_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let owner = self.owner.get().cloned();
        let registry = Arc::clone(&self.registry);
        let watchers = Arc::clone(&self.turn_end_watchers);
        tokio::spawn(async move {
            let mut persisted = None;
            let mut compaction_watch = title::CompactionWatch::default();
            loop {
                let observation = *observations.borrow_and_update();
                if let Some(ended_at) = observation.ended_at.filter(|time| Some(*time) != persisted)
                {
                    let mut registry = registry.write().await;
                    match registry.note_turn_ended(&session_id, ended_at) {
                        Ok(_) => persisted = Some(ended_at),
                        Err(error) => {
                            eprintln!(
                                "rpi-extcore: cannot persist turn end for {session_id}: {error}"
                            );
                        }
                    }
                    drop(registry);
                    // Manual `/compact` and threshold compaction both append a
                    // compaction entry before settlement, so one probe covers
                    // both anchors and never invents a third trigger.
                    if let Some(state) = owner.as_ref().and_then(|owner| owner.upgrade()) {
                        state
                            .note_compaction_anchor(
                                &session_id,
                                attached_ms,
                                &identity,
                                &mut compaction_watch,
                            )
                            .await;
                    }
                }
                if observation.closed || observations.changed().await.is_err() {
                    break;
                }
            }
            watchers
                .lock()
                .expect("turn-end watchers")
                .remove(&host_key);
            drop(identity);
        });
    }

    /// Mark a live session as recently used by a Web/API client. This is
    /// deliberately separate from `live_session`: internal probes and the
    /// reaper must not keep a session alive just by inspecting it.
    pub async fn touch_session(&self, id: &str) {
        // Check ownership after waiting for the activity lock. Retirement
        // removes the host before removing its timestamp.
        let mut activity = self.session_activity.write().await;
        let sessions = self.sessions.read().await;
        if sessions.contains_key(id) {
            activity.insert(id.to_owned(), Instant::now());
        }
    }

    /// Start an optional service-owned reaper for idle native hosts. Closing a
    /// host preserves its registry entry and native transcript; the next Web
    /// open can restore it. Between passes the reaper holds only a weak
    /// reference to the service. It exits on its next tick if ownership ended.
    pub fn spawn_idle_reaper(self: &Arc<Self>, timeout: Duration) -> tokio::task::JoinHandle<()> {
        let owner = Arc::downgrade(self);
        tokio::spawn(async move {
            let interval = timeout
                .min(Duration::from_secs(60))
                .max(Duration::from_secs(1));
            let mut ticker = tokio::time::interval(interval);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let Some(state) = owner.upgrade() else {
                    break;
                };
                if state.closing.load(std::sync::atomic::Ordering::Acquire) {
                    break;
                }
                state.reap_idle_sessions(timeout).await;
            }
        })
    }

    /// Run one bounded idle-retirement pass. Exposed for deterministic tests;
    /// the Web/HTTP adapter normally calls this through `spawn_idle_reaper`.
    pub async fn reap_idle_sessions(&self, timeout: Duration) {
        retirement::reap_idle(self, timeout).await;
    }

    pub async fn subscribe_events(
        &self,
        id: &str,
        after: Option<u64>,
    ) -> Option<crate::events::Subscription> {
        self.subscribe_events_with_epoch(id, after, None).await
    }

    pub async fn subscribe_events_with_epoch(
        &self,
        id: &str,
        after: Option<u64>,
        expected_epoch: Option<uuid::Uuid>,
    ) -> Option<crate::events::Subscription> {
        let session = self.live_session(id).await?;
        Some(crate::events::Subscription::new_with_epoch(&session, after, expected_epoch).await)
    }
    pub async fn shutdown(&self) {
        self.closing
            .store(true, std::sync::atomic::Ordering::Release);
        self.title_stop.send_replace(true);
        let _lifecycle = self.session_lifecycle.lock().await;
        let sessions: Vec<_> = self
            .sessions
            .read()
            .await
            .iter()
            .map(|(id, session)| (id.clone(), session.clone()))
            .collect();
        futures_util::future::join_all(sessions.iter().map(|(id, session)| async move {
            if session.is_shared_area() {
                session.shutdown().await;
                return;
            }
            if let Ok(fence) = session.resource_fence() {
                // Native runtime setters are not persisted. Only a fresh idle
                // owned-stop capture may be replayed on a later ordinary open.
                let _ = resources::capture_idle_settings_for_stop(self, id, session, &fence).await;
                session.retire_resources(&fence);
            }
            session.shutdown().await;
        }))
        .await;
        self.drain_title_tasks().await;
        // An observer for a retired host can still be waiting for the
        // registry even though the host has left the live session map.
        let settlements = self
            .turn_end_watchers
            .lock()
            .expect("turn-end watchers")
            .values()
            .filter_map(|watcher| {
                watcher
                    .observations
                    .borrow()
                    .ended_at
                    .map(|ended_at| (watcher.session_id.clone(), ended_at))
            })
            .collect::<Vec<_>>();
        let mut registry = self.registry.write().await;
        if let Err(error) = registry.flush_turn_ends(&settlements) {
            eprintln!("rpi-extcore: cannot persist turn ends on shutdown: {error}");
        }
    }
}

pub async fn list_projects(state: &Service) -> Value {
    // Linked worktrees are read outside the catalog lock: each entry shells out
    // to Git, and a project rename must not wait on that.
    let (entries, root) = {
        let projects = state.projects.read().await;
        (projects.entries.clone(), projects.root.clone())
    };
    let mut payload = vec![Value::Null; entries.len()];
    let mut reads = stream::iter(entries.into_iter().enumerate())
        .map(|(index, project)| async move {
            let worktrees = match state.project_worktree_workers.acquire().await {
                Ok(_permit) => workspace::worktree_paths(&project).await,
                Err(_) => Vec::new(),
            };
            (
                index,
                json!(ProjectPayload {
                    project: &project,
                    worktrees
                }),
            )
        })
        .buffer_unordered(PROJECT_WORKTREE_CONCURRENCY);
    while let Some((index, result)) = reads.next().await {
        payload[index] = result;
    }

    json!({"projects":payload, "defaultProjectId":state.default_project_id,"projectsRoot":root.to_string_lossy().trim_start_matches(r"\\?\")})
}

/// A `/projects` entry: the project exactly as its `Serialize` renders it,
/// plus the linked worktrees a preview may read.
#[derive(serde::Serialize)]
struct ProjectPayload<'a> {
    #[serde(flatten)]
    project: &'a Project,
    worktrees: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ProjectFoldersQuery {
    pub path: Option<String>,
}

pub async fn list_project_folders(state: &Service, query: ProjectFoldersQuery) -> workspace::Reply {
    let root = state.projects.read().await.root.clone();
    let relative = query.path.as_deref().unwrap_or("");
    let folders = workspace::child_directories(&root, relative).await?;
    Ok(json!({
        "root": root.to_string_lossy().trim_start_matches(r"\\?\"),
        "path": relative,
        "folders": folders
            .into_iter()
            .map(|(name, path)| json!({"name": name, "path": path}))
            .collect::<Vec<_>>(),
    }))
}

async fn project_by_id(state: &Service, id: &str) -> Result<Project, (ReplyKind, Value)> {
    state
        .projects
        .read()
        .await
        .entries
        .iter()
        .find(|p| p.id == id)
        .cloned()
        .ok_or_else(|| workspace::failure(ReplyKind::NotFound, "project is not configured"))
}

#[derive(Deserialize)]
pub struct CreateProjectRequest {
    pub name: String,
    pub path: Option<String>,
    #[serde(rename = "initGit", default)]
    pub init_git: bool,
}

pub async fn create_project(state: &Service, request: CreateProjectRequest) -> (ReplyKind, Value) {
    let _creation = state.project_creation.lock().await;
    let result = async {
        let prepared = {
            let projects = state.projects.read().await;
            if projects.entries.len() >= 200 {
                return Err("workspace supports up to 200 projects".into());
            }
            projects.prepare_add(&request.name, request.path.as_deref(), request.init_git)
        }?;
        // Serialize additions so capacity and duplicate checks remain valid.
        // Git can run while readers and metadata changes use the catalog.
        let project = prepared.initialize().await?;
        state.projects.write().await.publish_add(project)
    }
    .await;
    match result {
        Ok(project) => (ReplyKind::Created, json!({"project":project})),
        Err(error) => (ReplyKind::InvalidInput, json!({"error":error})),
    }
}

#[derive(Debug, Deserialize)]
pub struct RenameProjectRequest {
    pub name: String,
}

pub async fn rename_project(
    state: &Service,
    id: String,
    request: RenameProjectRequest,
) -> (ReplyKind, Value) {
    let mut projects = state.projects.write().await;
    match projects.rename(&id, &request.name).await {
        Ok(project) => (ReplyKind::Success, json!({"project": project})),
        Err(error) => (ReplyKind::InvalidInput, json!({"error": error})),
    }
}

pub async fn project_metadata(
    state: &Service,
    id: String,
    request: ProjectMetadataRequest,
) -> (ReplyKind, Value) {
    let mut projects = state.projects.write().await;
    match projects
        .set_archived(&id, request.archived.unwrap_or(false))
        .await
    {
        Ok(project) => (ReplyKind::Success, json!({"project": project})),
        Err(error) => (ReplyKind::InvalidInput, json!({"error": error})),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct ProjectMetadataRequest {
    pub archived: Option<bool>,
}

async fn session_project(state: &Service, id: &str) -> Result<Project, String> {
    let registry = state.registry.read().await;
    let project_id = registry
        .get(id)
        .and_then(|entry| entry.project_id.as_deref())
        .unwrap_or(&state.default_project_id)
        .to_owned();
    drop(registry);
    remembered_project(state, &project_id).await
}

async fn remembered_project(state: &Service, project_id: &str) -> Result<Project, String> {
    state
        .projects
        .read()
        .await
        .entries
        .iter()
        .find(|p| p.id == project_id)
        .cloned()
        .ok_or_else(|| "session project is no longer configured".into())
}

pub async fn upload_project_file(
    state: &Service,
    id: String,
    filename: String,
    bytes: Vec<u8>,
) -> workspace::Reply {
    workspace::upload(&project_by_id(state, &id).await?, &filename, &bytes).await
}

#[derive(Default, Deserialize)]
pub struct FileQuery {
    #[serde(default)]
    pub path: String,
    /// Linked worktree to read from; empty is the project root itself.
    #[serde(default)]
    pub root: String,
    #[serde(default)]
    pub staged: bool,
}
pub async fn project_files(state: &Service, id: String, query: FileQuery) -> workspace::Reply {
    workspace::files_at(&project_by_id(state, &id).await?, &query.root, &query.path).await
}
pub async fn project_file(state: &Service, id: String, query: FileQuery) -> workspace::Reply {
    workspace::file_at(&project_by_id(state, &id).await?, &query.root, &query.path).await
}
pub async fn project_image(
    state: &Service,
    id: String,
    query: FileQuery,
) -> Result<workspace::ProjectImage, (ReplyKind, Value)> {
    workspace::image_at(&project_by_id(state, &id).await?, &query.root, &query.path).await
}
pub async fn project_download(
    state: &Service,
    id: String,
    query: FileQuery,
) -> Result<workspace::ProjectDownload, (ReplyKind, Value)> {
    workspace::download_at(&project_by_id(state, &id).await?, &query.root, &query.path).await
}
pub async fn project_document(
    state: &Service,
    id: String,
    query: FileQuery,
) -> Result<workspace::ProjectDocument, (ReplyKind, Value)> {
    workspace::document_at(&project_by_id(state, &id).await?, &query.root, &query.path).await
}
pub async fn project_status(state: &Service, id: String) -> workspace::Reply {
    workspace::status(&project_by_id(state, &id).await?).await
}
pub async fn project_diff(state: &Service, id: String, query: FileQuery) -> workspace::Reply {
    workspace::diff(&project_by_id(state, &id).await?, &query.path, query.staged).await
}

#[derive(Debug, Deserialize)]
pub struct AuthRefreshRequest {
    pub provider: String,
}

fn auth_refresh_command(
    program: &std::path::Path,
    project: &std::path::Path,
    provider: &str,
) -> Command {
    let mut command = crate::process::background_command(program);
    command
        .args(["auth", "refresh", "--provider", provider])
        .current_dir(project)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command
}

pub async fn refresh_auth(state: &Service, request: AuthRefreshRequest) -> ServiceReply {
    let provider = request.provider.trim();
    if provider.is_empty() {
        return (
            ReplyKind::InvalidInput,
            json!({"error": "provider is required"}),
        )
            .into_reply();
    }
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        auth_refresh_command(&state.config.rpi_bin, &state.config.project, provider).status(),
    )
    .await;
    match result {
        Ok(Ok(status)) if status.success() => (
            ReplyKind::Success,
            json!({"provider": provider, "refreshed": true}),
        )
            .into_reply(),
        Ok(Ok(status)) => (
            ReplyKind::HostUnavailable,
            json!({
                "error": format!("OAuth refresh failed with exit status {status}")
            }),
        )
            .into_reply(),
        Ok(Err(error)) => (
            ReplyKind::HostUnavailable,
            json!({"error": format!("could not start OAuth refresh: {error}")}),
        )
            .into_reply(),
        Err(_) => (
            ReplyKind::Timeout,
            json!({"error": "OAuth refresh timed out"}),
        )
            .into_reply(),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct CreateSessionRequest {
    #[serde(rename = "projectId")]
    pub project_id: Option<String>,
    /// Omitted is legacy; an empty exact declaration is not a fallback.
    #[serde(default)]
    pub resources: Option<crate::resources::ResourceSelection>,
}

pub async fn create_session(
    state: &Service,
    requested: CreateSessionRequest,
) -> (ReplyKind, Value) {
    // The caller owns the wait. Once admitted, the service owns completion
    // through registry publication or native cleanup.
    let lifecycle = Arc::clone(&state.session_lifecycle).lock_owned().await;
    let owner = state.clone();
    tokio::spawn(async move {
        let _lifecycle = lifecycle;
        create_session_owned(&owner, requested).await
    })
    .await
    .unwrap_or_else(|_| {
        (
            ReplyKind::Internal,
            json!({"error":"session creation owner failed"}),
        )
    })
}

async fn create_session_owned(
    state: &Service,
    requested: CreateSessionRequest,
) -> (ReplyKind, Value) {
    if state.is_closing() {
        return session_start_unavailable();
    }
    let project = match project_by_id(
        state,
        requested
            .project_id
            .as_deref()
            .unwrap_or(&state.default_project_id),
    )
    .await
    {
        Ok(project) => project,
        Err(error) => return error,
    };
    let id = uuid::Uuid::new_v4().to_string();
    if let Some(selection) = requested.resources {
        if let Err(error) = resources::prepare_create(state, &id, &project, selection).await {
            return resources::reply_error(error);
        }
    }
    match spawn_host(state, &id, &project, false, None).await {
        Ok((session, record)) => {
            let ready = session.ready();
            let snapshot = session.snapshot().await;
            let saved = resources::publish_started_session(
                state,
                RegistryEntry {
                    session_id: id.clone(),
                    project_id: Some(project.id.clone()),
                    title: None,
                    title_source: None,
                    parent_session_id: None,
                    fork_entry_id: None,
                    relation: None,
                    created_at: snapshot.created_at,
                    updated_at: snapshot.updated_at,
                    last_turn_ended_at: None,
                },
                record,
            )
            .await;
            if let Err(error) = saved {
                session.shutdown().await;
                return error;
            }
            state.watch_turn_ends(&id, &session);
            state.sessions.write().await.insert(id.clone(), session);
            state.touch_session(&id).await;
            (
                ReplyKind::Created,
                json!({"sessionId": id, "projectId":project.id, "ready": ready, "status": "ready"}),
            )
        }
        Err(error) => (
            ReplyKind::HostUnavailable,
            json!({"error": error, "code": "host_start_failed"}),
        ),
    }
}

async fn spawn_host(
    state: &Service,
    id: &str,
    project: &Project,
    reopening: bool,
    saved_session: Option<PathBuf>,
) -> Result<
    (
        Arc<HostSession>,
        Option<crate::resources::ResourceConfiguration>,
    ),
    String,
> {
    let mut options = resources::host_options(state, id, project)
        .await
        .map_err(|e| e.to_string())?;
    options.saved_session = saved_session;
    let session = state.start_native_session(options, None, reopening).await?;
    match resources::prepare_open_observation(state, id, &session).await {
        Ok(record) => Ok((session, record)),
        Err(error) => {
            session.shutdown().await;
            Err(error.to_string())
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct ForkRequest {
    #[serde(rename = "entryId")]
    pub entry_id: Option<String>,
    pub title: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RenameRequest {
    pub title: String,
}

fn validated_title(title: Option<String>) -> Result<Option<String>, (ReplyKind, Value)> {
    let Some(title) = title else { return Ok(None) };
    let title = title.trim();
    if title.is_empty() || title.chars().count() > 120 || title.chars().any(char::is_control) {
        return Err((
            ReplyKind::InvalidInput,
            json!({
                "error": "title must contain 1-120 non-control characters",
                "code": "invalid_title"
            }),
        ));
    }
    Ok(Some(title.to_owned()))
}

pub async fn rename_session(state: &Service, id: String, request: RenameRequest) -> ServiceReply {
    let _lifecycle = state.session_lifecycle.lock().await;
    if state.registry.read().await.deletion(&id).is_some() {
        return retirement::deleting_error().into_reply();
    }
    let title = match validated_title(Some(request.title)) {
        Ok(Some(title)) => title,
        Ok(None) => unreachable!(),
        Err((status, body)) => return (status, body).into_reply(),
    };
    let known = state.registry.read().await.get(&id).is_some()
        || state.sessions.read().await.contains_key(&id);
    if !known {
        return (
            ReplyKind::NotFound,
            json!({"error": "unknown session", "code": "session_not_found"}),
        )
            .into_reply();
    }
    let renamed = match state.registry.write().await.rename(&id, title.clone()) {
        Ok(renamed) => renamed,
        Err(error) => return (ReplyKind::Internal, json!({"error": error})).into_reply(),
    };
    if !renamed {
        return (
            ReplyKind::NotFound,
            json!({"error": "unknown session", "code": "session_not_found"}),
        )
            .into_reply();
    }
    (ReplyKind::Success, json!({"sessionId": id, "title": title})).into_reply()
}

#[derive(Default, Deserialize)]
pub struct MetadataRequest {
    pub pinned: Option<bool>,
    pub archived: Option<bool>,
    pub tags: Option<Vec<String>>,
}

pub const MAX_BULK_METADATA_SESSIONS: usize = 64;

#[derive(Default, Deserialize)]
pub struct BulkMetadataRequest {
    #[serde(rename = "sessionIds")]
    pub session_ids: Vec<String>,
    pub patch: MetadataRequest,
}

pub async fn session_metadata(
    state: &Service,
    id: String,
    request: MetadataRequest,
) -> (ReplyKind, Value) {
    retirement::metadata(state, id, request).await
}

pub async fn bulk_session_metadata(
    state: &Service,
    request: BulkMetadataRequest,
) -> (ReplyKind, Value) {
    retirement::bulk_metadata(state, request).await
}

pub async fn fork_session(state: &Service, id: String, request: ForkRequest) -> ServiceReply {
    fork_session_impl(state, &id, request.entry_id, request.title).await
}

pub async fn clone_session(state: &Service, id: String, request: ForkRequest) -> ServiceReply {
    fork_session_impl(state, &id, request.entry_id, request.title).await
}

async fn fork_session_impl(
    state: &Service,
    source_id: &str,
    entry_id: Option<String>,
    requested_title: Option<String>,
) -> ServiceReply {
    let permit = match state.resource_workers.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            return (
                ReplyKind::Conflict,
                json!({"error":"fork operation at capacity"}),
            )
                .into_reply()
        }
    };
    // A queued caller owns this wait and its reserved permit. Once admitted,
    // transfer both guards to the owner for preparation and cleanup.
    let lifecycle = Arc::clone(&state.session_lifecycle).lock_owned().await;
    let owner = state.clone();
    let source_id = source_id.to_owned();
    tokio::spawn(async move {
        let _permit = permit;
        let _lifecycle = lifecycle;
        fork_session_owned(&owner, &source_id, entry_id, requested_title).await
    })
    .await
    .unwrap_or_else(|_| (ReplyKind::Internal, json!({"error":"fork owner failed"})).into_reply())
}
async fn fork_session_owned(
    state: &Service,
    source_id: &str,
    entry_id: Option<String>,
    requested_title: Option<String>,
) -> ServiceReply {
    if state.is_closing() {
        return session_start_unavailable().into_reply();
    }
    if let Err(error) = state.check_session_admission(source_id).await {
        return error.into_reply();
    }
    if let Err(error) = state.check_resource_storage(source_id) {
        return resources::reply_error(error).into_reply();
    }
    if state.registry.read().await.get(source_id).is_none()
        && state.sessions.read().await.get(source_id).is_none()
    {
        return (
            ReplyKind::NotFound,
            json!({"error": "unknown source session", "code": "session_not_found"}),
        )
            .into_reply();
    }
    let title = match validated_title(requested_title) {
        Ok(Some(title)) => (title, crate::naming::TITLE_SOURCE_USER),
        Ok(None) => (
            match entry_id {
                Some(_) => format!("Fork of {source_id}"),
                None => format!("Clone of {source_id}"),
            },
            // Provisional: the first prompt of the fork names it.
            crate::naming::TITLE_SOURCE_PLACEHOLDER,
        ),
        Err((status, body)) => return (status, body).into_reply(),
    };
    let (title, title_source) = title;
    let requested_id = uuid::Uuid::new_v4().to_string();
    let project = match session_project(state, source_id).await {
        Ok(project) => project,
        Err(error) => return (ReplyKind::InvalidInput, json!({"error":error})).into_reply(),
    };
    let mut fork_options = match resources::host_options(state, source_id, &project).await {
        Ok(options) => options,
        Err(error) => return resources::reply_error(error).into_reply(),
    };
    // Retain source admission through destination completion. Runtime setters
    // are not native transcript settings and must be captured from the live host.
    let source = state.live_session(source_id).await;
    let mut _source_fence = None;
    let mut live_settings = None;
    if let Some(source) = source.as_ref().filter(|_| fork_options.resources.is_some()) {
        let fence = match source.resource_fence() {
            Ok(fence) => fence,
            Err(error) => return resources::reply_error(error).into_reply(),
        };
        if source.snapshot().await.status != "closed" {
            let captured = async {
                let native = source.verify_resource_idle(&fence).await?;
                let observation = source.fenced_resource_state(&fence).await?;
                if let Some(crate::resources::ResourceStartup::Exact(selection)) =
                    &fork_options.resources
                {
                    observation.verify(source_id, selection)?;
                }
                resources::capture_settings(&source.launch_options()?, &native)
            }
            .await;
            let settings = match captured {
                Ok(settings) => settings,
                Err(error) => return resources::reply_error(error).into_reply(),
            };
            fork_options.model = settings.model.clone();
            fork_options.provider = settings.provider.clone();
            fork_options.permission_gate = settings.permission_gate;
            fork_options.bypass = settings.bypass;
            live_settings = Some(settings);
        }
        _source_fence = Some(fence);
    }
    fork_options.session_id = requested_id.clone();
    fork_options.fork_source = Some(source_id.to_owned());
    let session = match state
        .start_native_session(fork_options, entry_id.as_deref(), false)
        .await
    {
        Ok(session) => session,
        Err(error) => {
            return (
                ReplyKind::HostUnavailable,
                json!({"error": error, "code": "host_start_failed"}),
            )
                .into_reply()
        }
    };
    let state_response = session
        .send(json!({"type": "get_state", "id": uuid::Uuid::new_v4().to_string()}))
        .await;
    let (actual_id, forked_leaf) = match &state_response {
        Ok(response) if response["success"] == true => (
            response["data"]["sessionId"].as_str().map(str::to_owned),
            response["data"]["leafId"].as_str().map(str::to_owned),
        ),
        _ => (None, None),
    };
    let Some(actual_id) = actual_id else {
        session.shutdown().await;
        return (
            ReplyKind::HostUnavailable,
            json!({"error":"forked host did not return its session id"}),
        )
            .into_reply();
    };
    // `--fork-entry`/`--fork-position at` make the requested entry the new
    // branch leaf. A native host that predates those flags stores them as
    // unknown extension options and forks the whole source branch instead, so
    // verify the launch actually cut where the caller asked. Failing closed is
    // required: publishing a full copy as a message fork would report a
    // `forkEntryId` the transcript does not branch at.
    if let Some(target) = entry_id.as_deref() {
        if forked_leaf.as_deref() != Some(target) {
            session.shutdown().await;
            return (
                ReplyKind::InvalidInput,
                json!({
                    "error": format!(
                        "native host did not fork at entry {target}; it requires --fork-entry/--fork-position support"
                    ),
                    "code": "invalid_fork_entry"
                }),
            )
                .into_reply();
        }
    }
    if !tool_program_queries::valid_id(&actual_id)
        || state.registry.read().await.get(&actual_id).is_some()
        || state.sessions.read().await.contains_key(&actual_id)
    {
        session.shutdown().await;
        return (
            ReplyKind::HostUnavailable,
            json!({"error":"forked host returned an existing or invalid session id"}),
        )
            .into_reply();
    }
    // Native --fork does not consume requested_id. Bind its validated readback
    // once, before publishing this owner under the actual destination ID.
    if session.finalize_fork_destination(&actual_id).is_err() {
        session.shutdown().await;
        return (
            ReplyKind::HostUnavailable,
            json!({"error":"forked host destination identity unavailable"}),
        )
            .into_reply();
    }
    let prepared = resources::prepare_fork_selection(
        state,
        source_id,
        &actual_id,
        &session,
        live_settings.as_ref(),
    )
    .await;
    let record = match prepared {
        Ok(record) => record,
        Err(error) => {
            session.shutdown().await;
            return resources::reply_error(error).into_reply();
        }
    };
    let snapshot = session.snapshot().await;
    let saved = resources::publish_started_session(
        state,
        RegistryEntry {
            session_id: actual_id.clone(),
            project_id: Some(project.id.clone()),
            title: Some(title.clone()),
            title_source: Some(title_source.to_string()),
            parent_session_id: Some(source_id.to_string()),
            fork_entry_id: entry_id.clone(),
            relation: Some(if entry_id.is_some() { "fork" } else { "clone" }.into()),
            created_at: snapshot.created_at,
            updated_at: snapshot.updated_at,
            last_turn_ended_at: None,
        },
        record,
    )
    .await;
    if let Err(error) = saved {
        session.shutdown().await;
        return error.into_reply();
    }
    state.watch_turn_ends(&actual_id, &session);
    state
        .sessions
        .write()
        .await
        .insert(actual_id.clone(), session);
    state.touch_session(&actual_id).await;
    (
        ReplyKind::Created,
        json!({
            "sessionId": actual_id,
            "sourceSessionId": source_id,
            "entryId": entry_id,
            "status": "ready",
            "title": title,
        }),
    )
        .into_reply()
}

/// Reopen a remembered session whose native host is not running.
pub async fn open_session(state: &Service, id: String) -> (ReplyKind, Value) {
    // Transfer the admission guard to the owner so concurrent opens cannot
    // start two native writers for the same transcript.
    let lifecycle = Arc::clone(&state.session_lifecycle).lock_owned().await;
    let owner = state.clone();
    tokio::spawn(async move {
        let _lifecycle = lifecycle;
        open_session_owned(&owner, id).await
    })
    .await
    .unwrap_or_else(|_| {
        (
            ReplyKind::Internal,
            json!({"error":"session restoration owner failed"}),
        )
    })
}
async fn open_session_owned(state: &Service, id: String) -> (ReplyKind, Value) {
    if state.is_closing() {
        return session_start_unavailable();
    }
    if let Err(error) = state.check_session_admission(&id).await {
        return error;
    }
    if let Err(error) = state.check_resource_storage(&id) {
        return resources::reply_error(error);
    }
    if let Some(record) = state.registry.read().await.resource_configuration(&id) {
        if record.blocked() {
            return (
                ReplyKind::Conflict,
                json!({"error":"resource operation pending or blocked; retry the same operation explicitly"}),
            );
        }
    }
    let existing = state.sessions.read().await.get(&id).cloned();
    let mut saved_session = None;
    if let Some(session) = existing {
        let snapshot = session.snapshot().await;
        if snapshot.status != "closed" {
            state.touch_session(&id).await;
            let entry = state.registry.read().await.get(&id).cloned();
            return (
                ReplyKind::Success,
                json!({
                    "sessionId": id,
                    "status": snapshot.status,
                    "title": entry.as_ref().and_then(|entry|entry.title.clone()).or(snapshot.title),
                    "createdAt": entry.as_ref().map(|entry|entry.created_at).unwrap_or(snapshot.created_at),
                    "updatedAt": snapshot.updated_at,
                    "lastSeq": snapshot.last_seq,
                    "ready": snapshot.ready,
                }),
            );
        }
        if let Some(area) = session.ready()["sharedHostArea"].as_str() {
            return match state.attach_host_area_locked(area, Some(&id)).await {
                Ok(_) => (ReplyKind::Success, json!({"sessionId":id,"status":"ready"})),
                Err((kind, error)) => (kind, json!({"error":error})),
            };
        }
        match session.await_exit_confirmation().await {
            Ok(ExitConfirmation::Confirmed) => {
                state.sessions.write().await.remove(&id);
                state.session_activity.write().await.remove(&id);
            }
            Ok(ExitConfirmation::LocalSocketDisconnected) => {
                // The lost transport can't attest to writer retirement. Open
                // the existing file through native's exclusive writer lease;
                // leave the old host registered until replacement succeeds.
                let Some(root) = state.config.session_dir.clone() else {
                    return (
                        ReplyKind::HostUnavailable,
                        json!({"error":"local Host session directory unavailable"}),
                    );
                };
                let saved_id = id.clone();
                match tokio::task::spawn_blocking(move || {
                    crate::history::saved::locate(&root, &saved_id)
                })
                .await
                {
                    Ok(Ok(path)) => saved_session = Some(path),
                    Ok(Err(error)) => return resources::reply_error(error),
                    Err(_) => {
                        return (
                            ReplyKind::Unavailable,
                            json!({"error":"saved location owner failed"}),
                        )
                    }
                }
            }
            Err(error) => return resources::reply_error(error),
        }
    }
    let known = state.registry.read().await.get(&id).cloned();
    let Some(mut entry) = known else {
        return (
            ReplyKind::NotFound,
            json!({"error": "unknown session", "code": "session_not_found"}),
        );
    };
    let project = match session_project(state, &id).await {
        Ok(project) => project,
        Err(error) => return (ReplyKind::InvalidInput, json!({"error":error})),
    };
    match spawn_host(state, &id, &project, true, saved_session).await {
        Ok((session, record)) => {
            let snapshot = session.snapshot().await;
            // Configuration publication preserves the latest stored metadata,
            // even if a rename completed while the native candidate started.
            if let Some(latest) = state.registry.read().await.get(&id) {
                entry = latest.clone();
            }
            let saved = resources::publish_started_session(
                state,
                RegistryEntry {
                    session_id: id.clone(),
                    project_id: Some(project.id.clone()),
                    title: entry.title.clone(),
                    // `publish_record` merges into the existing entry, so the
                    // stored provenance survives this configuration write.
                    title_source: None,
                    parent_session_id: entry.parent_session_id.clone(),
                    fork_entry_id: entry.fork_entry_id.clone(),
                    relation: entry.relation.clone(),
                    created_at: entry.created_at,
                    updated_at: snapshot.updated_at,
                    last_turn_ended_at: None,
                },
                record,
            )
            .await;
            if let Err(error) = saved {
                session.shutdown().await;
                return error;
            }
            state.watch_turn_ends(&id, &session);
            state.sessions.write().await.insert(id.clone(), session);
            state.touch_session(&id).await;
            (
                ReplyKind::Success,
                json!({
                    "sessionId": id,
                    "status": snapshot.status,
                    "title": entry.title,
                    "createdAt": entry.created_at,
                    "updatedAt": snapshot.updated_at,
                    "lastSeq": snapshot.last_seq,
                    "ready": snapshot.ready,
                }),
            )
        }
        Err(error) => (
            ReplyKind::HostUnavailable,
            json!({"error": error, "code": "host_start_failed"}),
        ),
    }
}

#[derive(Default, Deserialize)]
pub struct SessionListQuery {
    #[serde(default)]
    pub q: Option<String>,
    #[serde(rename = "projectId", default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub archived: Option<bool>,
    #[serde(default)]
    pub pinned: Option<bool>,
}

pub async fn list_sessions(state: &Service, query: SessionListQuery) -> Value {
    let search = query
        .q
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);
    let tag = query
        .tag
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);
    let status_filter = query
        .status
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_lowercase);
    let project_names: HashMap<String, String> = if search.is_some() {
        state
            .projects
            .read()
            .await
            .entries
            .iter()
            .map(|project| (project.id.clone(), project.name.clone()))
            .collect()
    } else {
        HashMap::new()
    };
    // Capture matching metadata and host references together. A slow host
    // projection must not hold up unrelated registry or session-map writes.
    let candidates = {
        let sessions = state.sessions.read().await;
        let registry = state.registry.read().await;
        let mut candidates = Vec::new();
        for entry in registry.entries() {
            let project_id = entry
                .project_id
                .as_deref()
                .unwrap_or(&state.default_project_id);
            if query
                .project_id
                .as_deref()
                .is_some_and(|id| id != project_id)
            {
                continue;
            }
            let preferences = registry.preferences(&entry.session_id);
            if query
                .archived
                .is_some_and(|archived| archived != preferences.archived)
                || query
                    .pinned
                    .is_some_and(|pinned| pinned != preferences.pinned)
                || tag.as_ref().is_some_and(|tag| {
                    !preferences
                        .tags
                        .iter()
                        .any(|item| item.to_lowercase() == *tag)
                })
            {
                continue;
            }
            candidates.push((
                entry.clone(),
                preferences,
                registry.deletion(&entry.session_id).is_some(),
                sessions.get(&entry.session_id).cloned(),
            ));
        }
        candidates
    };
    let mut summaries = Vec::new();
    for (entry, preferences, deleting, session) in candidates {
        let snapshot = match session {
            Some(session) => Some(session.list_snapshot().await),
            None => None,
        };
        let project_id = entry
            .project_id
            .as_deref()
            .unwrap_or(&state.default_project_id);
        let title = entry.title.as_deref().or_else(|| {
            snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.title.as_deref())
        });
        let status = snapshot
            .as_ref()
            .map_or("offline", |snapshot| snapshot.status.as_str());
        if status_filter
            .as_deref()
            .is_some_and(|filter| filter != status.to_lowercase())
        {
            continue;
        }
        if let Some(search) = &search {
            let project_name = project_names.get(project_id).map_or("", String::as_str);
            let searchable = format!(
                "{} {} {}",
                title.unwrap_or_default(),
                entry.session_id,
                project_name
            )
            .to_lowercase();
            if !searchable.contains(search)
                && !preferences
                    .tags
                    .iter()
                    .any(|item| item.to_lowercase().contains(search))
            {
                continue;
            }
        }
        summaries.push(json!({
            "projectId": project_id,
            "pinned": preferences.pinned,
            "archived": preferences.archived,
            "deleting": deleting,
            "tags": preferences.tags,
            "sessionId": entry.session_id,
            "title": title,
            "status": status,
            "createdAt": entry.created_at,
            "updatedAt": snapshot
                .as_ref()
                .map(|snapshot| snapshot.updated_at.max(entry.updated_at))
                .unwrap_or(entry.updated_at),
            "lastTurnEndedAt": snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.last_turn_ended_at)
                .or(entry.last_turn_ended_at),
            "lastSeq": snapshot
                .as_ref()
                .map(|snapshot| snapshot.last_seq)
                .unwrap_or(0),
            "parentSessionId": entry.parent_session_id,
            "forkEntryId": entry.fork_entry_id,
            "relation": entry.relation,
            "error": snapshot.as_ref().and_then(|snapshot| snapshot.last_error.as_ref()),
            "latestSettlement": snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.latest_settlement.as_ref()),
        }));
    }
    // Sort by the last settled turn. A session that never settled a run
    // (fresh, or aborted before any settle) still competes by its latest
    // activity, so a brand-new session sits on top instead of falling behind
    // every tracked one.
    summaries.sort_by(|a, b| {
        let key = |entry: &Value| {
            entry["lastTurnEndedAt"]
                .as_u64()
                .unwrap_or_else(|| entry["updatedAt"].as_u64().unwrap_or_default())
        };
        let (a_key, b_key) = (key(a), key(b));
        b_key.cmp(&a_key).then_with(|| {
            a["sessionId"]
                .as_str()
                .unwrap_or_default()
                .cmp(b["sessionId"].as_str().unwrap_or_default())
        })
    });
    json!({"sessions": summaries})
}

pub async fn get_session(state: &Service, id: String) -> (ReplyKind, Value) {
    let (preferences, deleting) = {
        let registry = state.registry.read().await;
        (registry.preferences(&id), registry.deletion(&id).is_some())
    };
    let session = state.sessions.read().await.get(&id).cloned();
    let Some(session) = session else {
        let entry = state.registry.read().await.get(&id).cloned();
        let Some(entry) = entry else {
            return (ReplyKind::NotFound, json!({"error":"session not found"}));
        };
        return (
            ReplyKind::Success,
            json!({
                "sessionId": id,
                "pinned": preferences.pinned,
                "archived": preferences.archived,
                "tags": preferences.tags,
                "deleting": deleting,
                "status": "offline",
                "title": entry.title,
                "createdAt": entry.created_at,
                "updatedAt": entry.updated_at,
                "lastTurnEndedAt": entry.last_turn_ended_at,
                "lastSeq": 0,
                "parentSessionId": entry.parent_session_id,
                "forkEntryId": entry.fork_entry_id,
                "relation": entry.relation,
                "error": null,
            }),
        );
    };
    let snapshot = session.snapshot().await;
    let entry = state.registry.read().await.get(&id).cloned();
    (
        ReplyKind::Success,
        json!({
            "sessionId": id,
            "pinned": preferences.pinned,
            "archived": preferences.archived,
            "tags": preferences.tags,
            "deleting": deleting,
            "ready": snapshot.ready,
            "status": snapshot.status,
            "title": entry.as_ref().and_then(|entry| entry.title.clone()).or(snapshot.title),
            "createdAt": entry.as_ref().map(|entry| entry.created_at).unwrap_or(snapshot.created_at),
            "updatedAt": entry.as_ref().map(|entry| entry.updated_at.max(snapshot.updated_at)).unwrap_or(snapshot.updated_at),
            "lastTurnEndedAt": snapshot
                .last_turn_ended_at
                .or_else(|| entry.as_ref().and_then(|entry| entry.last_turn_ended_at)),
            "lastSeq": snapshot.last_seq,
            "parentSessionId": state
                .registry
                .read()
                .await
                .get(&id)
                .and_then(|entry| entry.parent_session_id.clone()),
            "forkEntryId": state
                .registry
                .read()
                .await
                .get(&id)
                .and_then(|entry| entry.fork_entry_id.clone()),
            "relation": state
                .registry
                .read()
                .await
                .get(&id)
                .and_then(|entry| entry.relation.clone()),
            "error": snapshot.last_error,
            "latestSettlement": snapshot.latest_settlement,
        }),
    )
}

pub async fn delete_session(state: &Service, id: String) -> ServiceReply {
    retirement::delete(state, id).await
}

pub async fn command(state: &Service, id: String, command: ApiCommand) -> (ReplyKind, Value) {
    state.touch_session(&id).await;
    if let Err(error) = state.check_session_admission(&id).await {
        return error;
    }
    if !protocol::SUPPORTED_COMMANDS.contains(&command.kind.as_str()) {
        return (
            ReplyKind::Unsupported,
            json!({
                "type": "response",
                "command": command.kind,
                "success": false,
                "error": "unsupported command"
            }),
        );
    }
    let session = state.sessions.read().await.get(&id).cloned();
    let Some(session) = session else {
        return (ReplyKind::NotFound, json!({"error":"session not found"}));
    };
    // A compaction names itself from the summary it produces, so it is scheduled
    // by the settlement watcher rather than here.
    let request_id = protocol::command_id(&command);
    let mut value = serde_json::to_value(&command).unwrap_or_else(|_| json!({}));
    value["id"] = request_id.clone();
    // Host admission coordinates this retained Arc with retirement, including
    // races after the metadata check. Unrelated lifecycle work must never delay
    // abort/dialog replies, so command admission takes no service-wide mutex.
    let result = session.send(value).await;
    let accepted_prompt = command
        .payload
        .get("message")
        .and_then(Value::as_str)
        .filter(|_| {
            command.kind == "prompt"
                && result.as_ref().is_ok_and(|response| {
                    response["success"] == true && response["data"]["accepted"] == true
                })
        });
    let anchor = if let Some(message) = accepted_prompt {
        match state.note_prompt_anchor(&id, &session, message).await {
            Ok(anchor) => anchor.map(|anchor| (anchor, message)),
            Err(error) => {
                // The native acknowledgement remains authoritative even when
                // the supplemental registry cannot store the fallback title.
                eprintln!("rpi-extcore: cannot set the prompt title for {id}: {error}");
                None
            }
        }
    } else {
        None
    };
    match result {
        Ok(response) => {
            if let Some((anchor, prompt)) = anchor {
                // Only a host that accepted the prompt starts a naming call.
                state.spawn_title_name(&id, &session, anchor, prompt).await;
            }
            (ReplyKind::Success, response)
        }
        Err(error) => (
            ReplyKind::HostUnavailable,
            protocol::response(Some(request_id), &command.kind, Err(error)),
        ),
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct SnapshotOptions {
    pub limit: Option<usize>,
    /// Skip the diagnostic history read on latency-sensitive transcript loads.
    /// The web client fetches this shortly after the conversation is visible.
    #[serde(rename = "includeHistory")]
    pub include_history: Option<bool>,
}

/// A read-only transcript snapshot plus the events that landed while it was
/// being taken, so a client can render history and then follow `?after=` live
/// without a gap or an overlap.
pub async fn snapshot(state: &Service, id: String) -> ServiceReply {
    snapshot_with_options(state, id, SnapshotOptions::default()).await
}

pub async fn snapshot_with_options(
    state: &Service,
    id: String,
    options: SnapshotOptions,
) -> ServiceReply {
    let session = state.sessions.read().await.get(&id).cloned();
    let Some(session) = session else {
        return (ReplyKind::NotFound, json!({"error":"session not found"})).into_reply();
    };
    state.touch_session(&id).await;
    let host_snapshot = session.snapshot().await;
    let start = host_snapshot.last_seq;
    // These are independent read-only requests. Dispatch both after the same
    // sequence boundary so snapshot latency is bounded by the slower request,
    // rather than the sum of both native RPC round trips.
    let messages_request = session.send(json!({
        "type": "get_messages",
        "id": uuid::Uuid::new_v4().to_string(),
        "limit": options.limit.unwrap_or(80).clamp(1, 400),
    }));
    // History is useful for the diagnostics panel, but it is not required to
    // paint the conversation. Allow latency-sensitive clients to defer it while
    // keeping the legacy default for other callers.
    let history_request = async {
        if options.include_history != Some(false) {
            Some(
                session
                    .send(json!({
                        "type": "get_history",
                        "id": uuid::Uuid::new_v4().to_string(),
                        "limit": 100,
                    }))
                    .await,
            )
        } else {
            None
        }
    };
    let (response, history_response) = tokio::join!(messages_request, history_request);
    let response = match response {
        Ok(response) => response,
        Err(error) => {
            return (
                ReplyKind::HostUnavailable,
                json!({"error": error, "code": "host_request_failed"}),
            )
                .into_reply();
        }
    };
    if response["success"] != Value::Bool(true) {
        let error = response["error"]
            .as_str()
            .unwrap_or("get_messages is not supported by this host");
        return (
            ReplyKind::Unsupported,
            json!({"error": error, "code": "snapshot_unsupported"}),
        )
            .into_reply();
    }
    let (last_seq, gap, events) = session.buffered_replay(Some(start)).await;
    if gap {
        return (
            ReplyKind::Conflict,
            json!({
                "error":"events changed too quickly while loading the snapshot; retry loading",
                "code":"snapshot_events_evicted"
            }),
        )
            .into_reply();
    }
    // Snapshot cursors belong to a particular live host. A reused session ID
    // may now point to a different host even if the original RPC succeeded.
    if !state
        .live_session(&id)
        .await
        .is_some_and(|current| Arc::ptr_eq(&current, &session))
    {
        return (
            ReplyKind::Conflict,
            json!({
                "error":"native session changed while loading the snapshot; retry loading",
                "code":"snapshot_host_changed"
            }),
        )
            .into_reply();
    }
    let mut snapshot = snapshot_payload(
        id,
        host_snapshot,
        response,
        history_response,
        last_seq,
        events,
    );
    snapshot["eventEpoch"] = session.event_epoch().to_string().into();
    snapshot.into_reply()
}

fn snapshot_payload(
    id: String,
    mut host_snapshot: crate::host::HostSnapshot,
    mut response: Value,
    history_response: Option<Result<Value, String>>,
    last_seq: u64,
    events: Vec<crate::host::BufferedEvent>,
) -> Value {
    let mut data = match response.get_mut("data").map(Value::take) {
        Some(Value::Object(fields)) => fields,
        _ => serde_json::Map::new(),
    };
    let history = history_response
        .and_then(Result::ok)
        .filter(|value| value["success"] == Value::Bool(true))
        .and_then(|mut value| value.get_mut("data").map(Value::take))
        .unwrap_or_else(|| json!({"records": [], "hasMore": false}));
    let latest_settlement = host_snapshot.latest_settlement.or_else(|| {
        history
            .get("records")
            .and_then(Value::as_array)
            .and_then(|records| {
                records
                    .iter()
                    .rev()
                    .find(|record| {
                        record.get("type").and_then(Value::as_str) == Some("operation_finished")
                    })
                    .cloned()
            })
    });
    let events = events
        .into_iter()
        .map(|event| {
            let mut value = event.value;
            crate::timing::refresh_event(&mut value);
            Value::Object(
                [
                    ("seq".to_owned(), event.seq.into()),
                    ("event".to_owned(), value),
                ]
                .into_iter()
                .collect(),
            )
        })
        .collect();
    let commands = host_snapshot
        .ready
        .get_mut("supportedCommands")
        .map(Value::take)
        .unwrap_or_default();
    // Construct the object from owned values. The generic json! value path
    // serializes borrowed values and would duplicate these large payloads.
    let mut snapshot: serde_json::Map<String, Value> = [
        ("sessionId", id.into()),
        ("supportedCommands", commands),
        ("status", host_snapshot.status.into()),
        ("latestSettlement", latest_settlement.unwrap_or_default()),
        (
            "pendingDialog",
            host_snapshot.pending_dialog.unwrap_or_default(),
        ),
        (
            "pendingDialogs",
            Value::Array(host_snapshot.pending_dialogs),
        ),
        ("history", history),
        ("lastSeq", last_seq.into()),
        ("events", Value::Array(events)),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect();
    for key in [
        "messages",
        "total",
        "truncated",
        "firstId",
        "lastId",
        "hasMore",
        "leafId",
        "pendingResume",
    ] {
        snapshot.insert(key.to_owned(), data.remove(key).unwrap_or_default());
    }
    Value::Object(snapshot)
}

pub fn replay_gap(after: Option<u64>, first: Option<u64>, latest: u64) -> bool {
    after.is_some_and(|after| {
        after > latest
            || (after < latest && first.is_none_or(|first| after.saturating_add(1) < first))
    })
}

/// Limit how long the version probe can wait on the native child.
const HOST_VERSION_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const HOST_VERSION_OUTPUT_LIMIT: usize = 16 * 1024;

fn probe_host_version(bin: &std::path::Path, budget: Duration) -> Option<String> {
    let cwd = std::env::current_dir().ok()?;
    let (ok, stdout, _) = crate::resources::local::invoke(
        bin,
        &cwd,
        &["--version".into()],
        HOST_VERSION_OUTPUT_LIMIT,
        budget,
    )
    .ok()?;
    if !ok {
        return None;
    }
    parse_host_version(&String::from_utf8_lossy(&stdout))
}

/// `rpi 0.24.0` becomes `0.24.0`. Only the first non-empty line counts, and the
/// token has to start with a digit, so a banner or an error never looks like a
/// version.
fn parse_host_version(stdout: &str) -> Option<String> {
    let line = stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let token = line.split_whitespace().next_back()?.trim_start_matches('v');
    token
        .chars()
        .next()
        .filter(|first| first.is_ascii_digit())
        .map(|_| token.to_string())
}

#[cfg(test)]
impl Service {
    pub(crate) async fn test_register_host(&self, id: &str, host: Arc<HostSession>) {
        self.sessions.write().await.insert(id.to_owned(), host);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn custom_registries_keep_project_catalogs_separate_after_legacy_load() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("projects").join("workspace");
        std::fs::create_dir_all(&project).unwrap();
        let start = |name| {
            Service::new(BackendConfig {
                project: project.clone(),
                registry: root.path().join(name),
                ..BackendConfig::default()
            })
        };
        let rename = |name: &str| RenameProjectRequest { name: name.into() };
        let legacy = start("sessions.json").unwrap();
        let project_id = legacy.default_project_id.clone();
        assert_eq!(
            rename_project(&legacy, project_id.clone(), rename("Prior catalog"))
                .await
                .0,
            ReplyKind::Success
        );
        let legacy_path = root.path().join("projects.json");
        let original = std::fs::read(&legacy_path).unwrap();
        legacy.shutdown().await;

        let first = start("a.json").unwrap();
        let second = start("b.json").unwrap();
        for (service, title) in [(&first, "First name"), (&second, "Second name")] {
            assert_eq!(
                service.projects.read().await.entries[0].name,
                "Prior catalog"
            );
            assert_eq!(
                rename_project(service, project_id.clone(), rename(title))
                    .await
                    .0,
                ReplyKind::Success
            );
            service.shutdown().await;
        }
        assert_eq!(std::fs::read(&legacy_path).unwrap(), original);
        for (registry, title) in [
            ("a.json", "First name"),
            ("b.json", "Second name"),
            ("sessions.json", "Prior catalog"),
        ] {
            let reopened = start(registry).unwrap();
            assert_eq!(reopened.projects.read().await.entries[0].name, title);
            reopened.shutdown().await;
        }
        std::fs::write(
            root.path().join(".rpi-project-catalogs/a.json"),
            b"corrupt catalog",
        )
        .unwrap();
        assert!(start("a.json").is_err());
    }

    #[test]
    fn host_version_parses_the_native_banner() {
        assert_eq!(
            parse_host_version("rpi 0.24.0\n"),
            Some("0.24.0".to_string())
        );
        assert_eq!(
            parse_host_version("rpi v0.24.0"),
            Some("0.24.0".to_string())
        );
        assert_eq!(
            parse_host_version("\n  rpi 1.2.3  \nsecond line"),
            Some("1.2.3".to_string())
        );
        // A banner, an error or an empty answer must never become a version.
        for rejected in ["", "rpi", "error: unknown flag --version", "  "] {
            assert_eq!(parse_host_version(rejected), None, "{rejected:?}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_host_version_waiter_does_not_start_a_second_probe() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("rpi-probe");
        std::fs::write(
            &bin,
            "#!/bin/sh\nprintf 'started\\n' >> \"$0.calls\"\nwhile [ ! -f \"$0.release\" ]; do sleep 0.01; done\nprintf 'rpi 9.9.9\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let service = Service::new(BackendConfig {
            project: root.path().to_path_buf(),
            registry: root.path().join("registry.json"),
            rpi_bin: bin,
            ..BackendConfig::default()
        })
        .unwrap();
        let first = tokio::spawn({
            let service = service.clone();
            async move { service.host_version().await }
        });
        let calls = root.path().join("rpi-probe.calls");
        tokio::time::timeout(Duration::from_secs(3), async {
            while !calls.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        let next = service.host_version();
        tokio::pin!(next);
        assert!(futures_util::poll!(&mut next).is_pending());
        std::fs::write(root.path().join("rpi-probe.release"), "").unwrap();
        assert_eq!(next.await.as_deref(), Some("9.9.9"));
        assert_eq!(service.host_version().await.as_deref(), Some("9.9.9"));
        assert_eq!(std::fs::read_to_string(calls).unwrap().lines().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn host_version_probes_the_binary_and_ignores_failures() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("rpi-host-version-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let script = |name: &str, body: &str| {
            let path = root.join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };
        let good = script("rpi-good", "#!/bin/sh\nprintf 'rpi 9.9.9\\n'\n");
        assert_eq!(
            probe_host_version(&good, HOST_VERSION_TIMEOUT),
            Some("9.9.9".to_string())
        );
        let failing = script("rpi-failing", "#!/bin/sh\nexit 3\n");
        assert_eq!(probe_host_version(&failing, HOST_VERSION_TIMEOUT), None);
        let oversized = script(
            "rpi-oversized",
            "#!/bin/sh\nprintf 'rpi 9.9.9\\n'\ndd if=/dev/zero bs=1024 count=32 2>/dev/null\n",
        );
        assert_eq!(probe_host_version(&oversized, HOST_VERSION_TIMEOUT), None);
        assert_eq!(
            probe_host_version(&root.join("missing"), HOST_VERSION_TIMEOUT),
            None
        );
        let stalled = script(
            "rpi-stalled",
            "#!/bin/sh\nprintf '%s\\n' \"$$\" > \"$0.pid\"\nexec sleep 30\n",
        );
        assert_eq!(probe_host_version(&stalled, Duration::from_secs(2)), None);
        let pid = std::fs::read_to_string(root.join("rpi-stalled.pid")).unwrap();
        let signal = |flag: &str| {
            std::process::Command::new("kill")
                .args([flag, pid.trim()])
                .stderr(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        let still_running = signal("-0");
        if still_running {
            signal("-KILL");
        }
        let _ = std::fs::remove_dir_all(&root);
        assert!(!still_running, "timed-out version probe survived cleanup");
    }

    #[tokio::test]
    async fn host_version_publishes_missing_binary_result_to_each_waiter() {
        let root = tempfile::tempdir().unwrap();
        let service = Service::new(BackendConfig {
            project: root.path().to_path_buf(),
            registry: root.path().join("registry.json"),
            rpi_bin: root.path().join("not-installed"),
            ..BackendConfig::default()
        })
        .unwrap();
        let versions = tokio::time::timeout(Duration::from_secs(3), async {
            let (first, second) = tokio::join!(service.host_version(), service.host_version());
            (first, second, service.host_version().await)
        })
        .await
        .unwrap();
        assert_eq!(versions, (None, None, None));
    }

    #[tokio::test]
    async fn settlement_updates_last_turn_end_and_recent_order() {
        let root = std::env::temp_dir().join(format!("rpi-settle-order-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let service = Service::new(BackendConfig {
            project: root.clone(),
            registry: root.join("sessions.json"),
            ..BackendConfig::default()
        })
        .unwrap();
        let older = uuid::Uuid::new_v4().to_string();
        let newer = uuid::Uuid::new_v4().to_string();
        {
            let mut registry = service.registry.write().await;
            for (id, updated_at) in [(&older, 900_u64), (&newer, 800_u64)] {
                registry
                    .upsert(RegistryEntry {
                        session_id: id.clone(),
                        project_id: Some(service.default_project_id.clone()),
                        title: None,
                        title_source: None,
                        parent_session_id: None,
                        fork_entry_id: None,
                        relation: None,
                        created_at: 0,
                        updated_at,
                        last_turn_ended_at: None,
                    })
                    .unwrap();
            }
        }
        let (writer, _peer) = tokio::io::duplex(2048);
        let (older_host, older_events) = HostSession::test_connection(writer, 32);
        let (writer, _peer) = tokio::io::duplex(2048);
        let (newer_host, newer_events) = HostSession::test_connection(writer, 32);
        service.watch_turn_ends(&older, &older_host);
        service.watch_turn_ends(&newer, &newer_host);
        service.test_register_host(&older, older_host).await;
        service.test_register_host(&newer, newer_host).await;

        older_events
            .send_projected(json!({"type":"agent_settled","outcome":"completed"}))
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        newer_events
            .send_projected(json!({"type":"agent_settled","outcome":"completed"}))
            .await;

        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let list = list_sessions(&service, SessionListQuery::default()).await;
                let first = list["sessions"][0]["sessionId"]
                    .as_str()
                    .unwrap_or_default();
                if first == newer {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("settlement timestamps must be persisted");

        let list = list_sessions(&service, SessionListQuery::default()).await;
        assert_eq!(list["sessions"][0]["sessionId"], newer);
        let newer_ended = list["sessions"][0]["lastTurnEndedAt"]
            .as_u64()
            .expect("settlement time is recorded");
        let older_ended = list["sessions"][1]["lastTurnEndedAt"]
            .as_u64()
            .expect("settlement time is recorded");
        assert!(newer_ended >= older_ended);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn snapshot_payload_reuses_owned_native_json() {
        let (writer, _peer) = tokio::io::duplex(1024);
        let (host, _events) = HostSession::test_connection(writer, 8);
        let messages = json!({"data":{"messages":[{"content":"native body"}],"total":1}});
        let history = json!({"success":true,"data":{"records":[{"type":"operation_finished","content":"history body"}]}});
        let events = vec![crate::host::BufferedEvent {
            seq: 7,
            value: json!({"type":"message_update","text":"live body"}),
        }];
        let addresses = [
            messages["data"]["messages"][0]["content"]
                .as_str()
                .unwrap()
                .as_ptr(),
            history["data"]["records"][0]["content"]
                .as_str()
                .unwrap()
                .as_ptr(),
            events[0].value["text"].as_str().unwrap().as_ptr(),
        ];
        let payload = snapshot_payload(
            "test".into(),
            host.snapshot().await,
            messages,
            Some(Ok(history)),
            7,
            events,
        );
        let retained = [
            &payload["messages"][0]["content"],
            &payload["history"]["records"][0]["content"],
            &payload["events"][0]["event"]["text"],
        ];
        assert_eq!(
            retained.map(|value| value.as_str().unwrap()),
            ["native body", "history body", "live body"]
        );
        for (index, (value, address)) in retained.into_iter().zip(addresses).enumerate() {
            assert_eq!(
                value.as_str().unwrap().as_ptr(),
                address,
                "payload {index} copied its text buffer"
            );
        }
        assert_eq!(
            payload["latestSettlement"],
            payload["history"]["records"][0]
        );
        assert_eq!(payload["events"][0]["seq"], 7);
    }

    #[tokio::test]
    async fn snapshot_payload_preserves_defaults_when_native_metadata_is_absent() {
        let (writer, _peer) = tokio::io::duplex(1024);
        let (host, _events) = HostSession::test_connection(writer, 8);
        let payload = snapshot_payload(
            "test".into(),
            host.snapshot().await,
            json!({"data":"invalid root"}),
            None,
            0,
            Vec::new(),
        );
        assert_eq!(payload["messages"], Value::Null);
        assert_eq!(payload["leafId"], Value::Null);
        assert_eq!(payload["history"], json!({"records":[],"hasMore":false}));
        assert_eq!(payload["events"], json!([]));
    }

    #[tokio::test]
    async fn snapshot_limits_native_history_without_losing_the_earlier_cursor() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let root = std::env::temp_dir().join(format!("rpi-snapshot-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let service = Service::new(BackendConfig {
            project: root.clone(),
            registry: root.join("sessions.json"),
            ..BackendConfig::default()
        })
        .unwrap();
        let (writer, peer) = tokio::io::duplex(4096);
        let (session, replies) = HostSession::test_connection(writer, 16);
        service
            .sessions
            .write()
            .await
            .insert("history".into(), session);
        let fixture = tokio::spawn(async move {
            let mut lines = BufReader::new(peer).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                let request: Value = serde_json::from_str(&line).unwrap();
                let data = if request["type"] == "get_messages" {
                    let limit = request["limit"].as_u64().unwrap_or(400);
                    json!({
                        "messages": (1000-limit..1000).map(|id| json!({"entryId":id.to_string(),"role":"user","content":"history"})).collect::<Vec<_>>(),
                        "total": 1000, "firstId": (1000-limit).to_string(), "hasMore": true
                    })
                } else {
                    json!({"records":[],"hasMore":false})
                };
                replies
                    .send(json!({"type":"response","id":request["id"],"success":true,"data":data}))
                    .unwrap();
            }
        });
        for (limit, expected) in [(None, 80), (Some(10), 10), (Some(0), 1), (Some(999), 400)] {
            let result = snapshot_with_options(
                &service,
                "history".into(),
                SnapshotOptions {
                    limit,
                    include_history: None,
                },
            )
            .await;
            assert_eq!(result.kind, ReplyKind::Success);
            assert_eq!(result.value["messages"].as_array().unwrap().len(), expected);
            assert_eq!(result.value["firstId"], (1000 - expected).to_string());
            assert_eq!(result.value["hasMore"], true);
            assert_eq!(result.value["total"], 1000);
        }
        fixture.abort();
        service.shutdown().await;
        drop(service);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[tokio::test]
    async fn root_snapshot_retries_when_the_native_host_is_replaced_during_the_read() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let root = tempfile::tempdir().unwrap();
        let service = Arc::new(
            Service::new(BackendConfig {
                project: root.path().into(),
                registry: root.path().join("sessions.json"),
                ..BackendConfig::default()
            })
            .unwrap(),
        );
        let (first_writer, first_peer) = tokio::io::duplex(4096);
        let (first_host, first_replies) = HostSession::test_connection(first_writer, 16);
        service
            .sessions
            .write()
            .await
            .insert("history".into(), first_host);
        let (second_writer, second_peer) = tokio::io::duplex(4096);
        let (second_host, second_replies) = HostSession::test_connection(second_writer, 16);

        let options = SnapshotOptions {
            include_history: Some(false),
            ..Default::default()
        };
        let read_snapshot = || {
            let service = Arc::clone(&service);
            let options = options.clone();
            tokio::spawn(
                async move { snapshot_with_options(&service, "history".into(), options).await },
            )
        };

        let first_read = read_snapshot();
        let request: Value = serde_json::from_str(
            &BufReader::new(first_peer)
                .lines()
                .next_line()
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        service
            .sessions
            .write()
            .await
            .insert("history".into(), second_host);
        first_replies
            .send(json!({"type":"response","id":request["id"],"success":true,
                "data":{"messages":[{"entryId":"old-host"}]}}))
            .unwrap();

        let result = first_read.await.unwrap();
        assert_eq!(result.kind, ReplyKind::Conflict, "{}", result.value);
        assert_eq!(result.value["code"], "snapshot_host_changed");

        second_replies
            .send_projected(json!({"type":"message_start"}))
            .await;
        let second_read = read_snapshot();
        let request: Value = serde_json::from_str(
            &BufReader::new(second_peer)
                .lines()
                .next_line()
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        second_replies
            .send(json!({"type":"response","id":request["id"],"success":true,
                "data":{"messages":[{"entryId":"new-host"}]}}))
            .unwrap();
        let result = second_read.await.unwrap();
        assert_eq!(result.kind, ReplyKind::Success);
        assert_eq!(result.value["messages"][0]["entryId"], "new-host");
        assert_eq!(result.value["lastSeq"], 1);
        service.shutdown().await;
    }

    #[tokio::test]
    async fn snapshot_retries_when_byte_eviction_crosses_its_boundary() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let root = tempfile::tempdir().unwrap();
        let service = Service::new(BackendConfig {
            project: root.path().into(),
            registry: root.path().join("sessions.json"),
            ..BackendConfig::default()
        })
        .unwrap();
        let (writer, peer) = tokio::io::duplex(4096);
        let (session, peer_events) = HostSession::test_connection(writer, 16);
        service
            .sessions
            .write()
            .await
            .insert("history".into(), session);
        let fixture = tokio::spawn(async move {
            let mut lines = BufReader::new(peer).lines();
            for index in 0..2 {
                let request: Value =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(request["type"], "get_messages");
                if index == 0 {
                    peer_events
                        .send_projected(
                            json!({"type":"message_end","text":"x".repeat(8 * 1024 * 1024)}),
                        )
                        .await;
                }
                peer_events
                    .send(json!({"type":"response","id":request["id"],"success":true,"data":{"messages":[]}}))
                    .unwrap();
            }
        });
        let options = SnapshotOptions {
            include_history: Some(false),
            ..Default::default()
        };
        let first = snapshot_with_options(&service, "history".into(), options.clone()).await;
        assert_eq!(first.kind, ReplyKind::Conflict);
        assert_eq!(first.value["code"], "snapshot_events_evicted");
        let retry = snapshot_with_options(&service, "history".into(), options).await;
        assert_eq!(retry.kind, ReplyKind::Success);
        assert_eq!(retry.value["lastSeq"], 1);
        assert_eq!(retry.value["events"], json!([]));
        fixture.await.unwrap();
        service.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_auth_refresh_terminates_its_native_process() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("rpi-auth-cancel-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let host = root.join("host");
        std::fs::write(&host, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o700)).unwrap();
        let mut child = auth_refresh_command(&host, &root, "test").spawn().unwrap();
        let pid = child.id().unwrap().to_string();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), async move {
                child.wait().await
            })
            .await
            .is_err()
        );
        let mut terminated = false;
        for _ in 0..100 {
            let alive = Command::new("kill")
                .args(["-0", &pid])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await
                .unwrap()
                .success();
            if !alive {
                terminated = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        if !terminated {
            let _ = Command::new("kill").args(["-KILL", &pid]).status().await;
        }
        std::fs::remove_dir_all(root).unwrap();
        assert!(terminated, "timed-out refresh must not survive the request");
    }
    #[test]
    fn event_replay_detects_eviction_and_restarted_sequence() {
        assert!(replay_gap(Some(10), Some(100), 200));
        assert!(replay_gap(Some(100), Some(1), 20));
        assert!(!replay_gap(Some(99), Some(100), 200));
        assert!(!replay_gap(Some(200), Some(100), 200));
        assert!(replay_gap(Some(199), None, 200));
        assert!(!replay_gap(Some(200), None, 200));
        assert!(!replay_gap(None, None, 200));
    }
    #[test]
    fn prompt_placeholders_keep_the_previous_sidebar_shape() {
        assert_eq!(
            crate::naming::fallback_title("\n\n  Fix the parser  \nmore"),
            "Fix the parser"
        );
        let title = crate::naming::fallback_title(&"x".repeat(120));
        assert_eq!(title.chars().count(), 61);
        assert!(title.ends_with('…'));
    }
}

#[cfg(test)]
mod run_timing_service_tests {
    use super::*;

    #[tokio::test]
    async fn admitted_timing_reader_allows_other_session_changes_and_revalidates_the_source() {
        let root = tempfile::tempdir().unwrap();
        let timing_session = uuid::Uuid::new_v4().to_string();
        let other_session = uuid::Uuid::new_v4().to_string();
        let registry = root.path().join("registry.json");
        std::fs::write(
            &registry,
            json!({"sessions":[{"sessionId":timing_session},{"sessionId":other_session}]})
                .to_string(),
        )
        .unwrap();
        std::fs::write(
            root.path().join(format!("{timing_session}.jsonl")),
            format!(
                "{}\n",
                json!({"kind":"header","version":4,"id":timing_session})
            ),
        )
        .unwrap();
        let state = Service::new(BackendConfig {
            project: root.path().to_path_buf(),
            registry,
            session_dir: Some(root.path().into()),
            ..BackendConfig::default()
        })
        .unwrap();
        let mut timing = Box::pin(run_timings(
            &state,
            timing_session.clone(),
            RunTimingsQuery::default(),
        ));
        let during_read = {
            let _cache = state.run_timing_cache.lock().unwrap();
            assert!(futures_util::poll!(&mut timing).is_pending());
            assert_eq!(state.run_timing_workers.available_permits(), 1);
            let mut rename = Box::pin(rename_session(
                &state,
                other_session,
                RenameRequest {
                    title: "Other session".into(),
                },
            ));
            futures_util::poll!(&mut rename)
        };
        assert!(
            matches!(
                during_read,
                std::task::Poll::Ready(ServiceReply {
                    kind: ReplyKind::Success,
                    ..
                })
            ),
            "{during_read:?}"
        );
        assert_eq!(timing.await.kind, ReplyKind::Success);

        let mut timing = Box::pin(run_timings(
            &state,
            timing_session.clone(),
            RunTimingsQuery::default(),
        ));
        {
            let _cache = state.run_timing_cache.lock().unwrap();
            assert!(futures_util::poll!(&mut timing).is_pending());
            let _lifecycle = state.session_lifecycle.try_lock().unwrap();
            let mut registry = state.registry.try_write().unwrap();
            let mut replacement = registry.get(&timing_session).unwrap().clone();
            replacement.created_at += 1;
            assert!(registry.remove(&timing_session).unwrap());
            registry.upsert(replacement).unwrap();
        }
        let stale = timing.await;
        assert_eq!(stale.kind, ReplyKind::Conflict);
        assert_eq!(
            stale.value["error"],
            "session timing source changed; retry without a cursor"
        );
        state.shutdown().await;
    }

    #[tokio::test]
    async fn queued_timing_reader_leaves_other_session_lifecycle_operations_available() {
        let root = tempfile::tempdir().unwrap();
        let timing_session = uuid::Uuid::new_v4().to_string();
        let other_session = uuid::Uuid::new_v4().to_string();
        let registry = root.path().join("registry.json");
        std::fs::write(
            &registry,
            json!({"sessions":[{"sessionId":timing_session},{"sessionId":other_session}]})
                .to_string(),
        )
        .unwrap();
        let state = Service::new(BackendConfig {
            project: root.path().to_path_buf(),
            registry,
            ..BackendConfig::default()
        })
        .unwrap();
        let workers = state.run_timing_workers.acquire_many(2).await.unwrap();
        let mut timing = Box::pin(run_timings(
            &state,
            timing_session,
            RunTimingsQuery::default(),
        ));
        assert!(futures_util::poll!(&mut timing).is_pending());
        let mut rename = Box::pin(rename_session(
            &state,
            other_session,
            RenameRequest {
                title: "Other session".into(),
            },
        ));
        let during_timing_pressure = futures_util::poll!(&mut rename);
        drop(timing);
        drop(workers);
        drop(rename);
        state.shutdown().await;

        assert!(matches!(
            during_timing_pressure,
            std::task::Poll::Ready(ServiceReply {
                kind: ReplyKind::Success,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn run_timings_reads_known_native_transcripts_without_starting_a_host() {
        let root =
            std::env::temp_dir().join(format!("rpi-timing-service-{}", uuid::Uuid::new_v4()));
        let sessions = root.join(".rpi/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let state = Service::new(BackendConfig {
            project: root.clone(),
            registry: root.join("registry.json"),
            session_dir: Some(PathBuf::from(".rpi/sessions")),
            rpi_bin: root.join("must-not-start.exe"),
            ..BackendConfig::default()
        })
        .unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let query = || RunTimingsQuery {
            entry_ids: vec!["actual".into()],
            cursor: None,
            all: false,
        };
        assert_eq!(
            run_timings(&state, "../escape".into(), query()).await.kind,
            ReplyKind::InvalidInput
        );
        assert_eq!(
            run_timings(&state, id.clone(), query()).await.kind,
            ReplyKind::NotFound
        );
        state
            .registry
            .write()
            .await
            .upsert(RegistryEntry {
                session_id: id.clone(),
                project_id: Some(state.default_project_id.clone()),
                title: None,
                title_source: None,
                parent_session_id: None,
                fork_entry_id: None,
                relation: None,
                created_at: 0,
                updated_at: 0,
                last_turn_ended_at: None,
            })
            .unwrap();
        let rows = [
            json!({"kind":"header","version":4,"id":id}),
            json!({"kind":"record","type":"operation_started","id":"run","timestamp":1234,"lane":"main","intent":{"kind":"run"}}),
            json!({"kind":"entry","type":"message","id":"actual","lane":"main","message":{"role":"assistant","content":[{"type":"toolCall","id":"tool","name":"read"}]}}),
            json!({"kind":"record","type":"operation_finished","id":"finish","runId":"run","timestamp":7890,"lane":"main","outcome":"completed"}),
        ];
        let path = sessions.join(format!("2026_{id}.jsonl"));
        std::fs::write(
            &path,
            rows.iter().map(|v| format!("{v}\n")).collect::<String>(),
        )
        .unwrap();
        let before = std::fs::read(state.config.registry.clone()).unwrap();
        let reply = run_timings(&state, id.clone(), query()).await;
        assert_eq!(reply.kind, ReplyKind::Success);
        assert_eq!(
            reply.value["timings"][0],
            json!({"runId":"run","lane":"main","finalEntryId":"actual","startedAt":1234,"finishedAt":7890,"elapsedMs":6656,"outcome":"completed"})
        );
        assert_eq!(reply.value["complete"], true);
        assert!(reply.value["cursor"].is_string());
        let bad = run_timings(
            &state,
            id.clone(),
            RunTimingsQuery {
                cursor: Some("invalid".into()),
                ..query()
            },
        )
        .await;
        assert_eq!(bad.kind, ReplyKind::Conflict);
        let empty = run_timings(&state, id, RunTimingsQuery::default()).await;
        assert_eq!(empty.kind, ReplyKind::Success);
        assert_eq!(empty.value["timings"], json!([]));
        assert!(state.sessions.read().await.is_empty());
        assert_eq!(
            std::fs::read(state.config.registry.clone()).unwrap(),
            before
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
