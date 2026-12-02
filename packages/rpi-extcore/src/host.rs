use serde_json::{json, Value};
mod admission;
mod child;
#[cfg(unix)]
pub(crate) mod local_socket;
mod replay;
mod resources;
mod startup;
use admission::{ExecutionAdmission, ExecutionProjection, ExecutionTicket};
use replay::ReplayHistory;
pub(crate) use resources::{ExitConfirmation, ResourceFence};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex as StdMutex, OnceLock,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{broadcast, mpsc, oneshot, Mutex, RwLock},
};

async fn read_startup_frame(
    reader: &mut (impl AsyncBufRead + Unpin),
    deadline: tokio::time::Instant,
    timeout_error: &str,
) -> Result<Value, String> {
    let mut line = String::new();
    let count = tokio::time::timeout_at(deadline, reader.take(1024 * 1024).read_line(&mut line))
        .await
        .map_err(|_| timeout_error.to_string())?
        .map_err(|error| format!("failed to read rpi ready frame: {error}"))?;
    if count == 0 {
        return Err("native rpi host closed stdout before ready (EOF)".into());
    }
    if count == 1024 * 1024 && !line.ends_with('\n') {
        return Err("rpi ready frame exceeds startup frame limit".into());
    }
    serde_json::from_str(line.trim()).map_err(|error| format!("invalid rpi ready frame: {error}"))
}

async fn read_ready(
    reader: &mut (impl AsyncBufRead + Unpin),
    timeout: Duration,
) -> Result<Value, String> {
    let ready = read_startup_frame(
        reader,
        tokio::time::Instant::now() + timeout,
        "native rpi host startup timed out",
    )
    .await?;
    if ready["type"] != "ready" || ready["protocol"] != "rpi" {
        return Err("native child did not advertise protocol rpi".into());
    }
    Ok(ready)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

type Pending = Arc<StdMutex<HashMap<String, oneshot::Sender<Result<Value, String>>>>>;
type Worker = Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>;

enum CommandControl {
    Tools(rpi_mcp_core::Control),
    FileIO(crate::file_io::FileIOCancellation),
    Execution(ExecutionTicket),
}
impl CommandControl {
    fn cancelled(&self) -> bool {
        match self {
            Self::Tools(c) => c.check().is_err(),
            Self::FileIO(c) => c.is_cancelled(),
            // Atomic publication vs an unsent caller rollback, immediately
            // before writing. A cancelled queued intent must never be written.
            Self::Execution(ticket) => !ticket.published(),
        }
    }
}

struct Outbound {
    value: Value,
    pending_id: Option<String>,
    control: Option<CommandControl>,
}

/// A bridge can use correlation/writing without retaining its owning session.
#[derive(Clone)]
pub(crate) struct BridgeCommands {
    commands: mpsc::Sender<Outbound>,
    pending: Pending,
    runtime: std::sync::Weak<HostRuntime>,
}
impl BridgeCommands {
    pub async fn respond(&self, value: Value, control: rpi_mcp_core::Control) {
        let Some(runtime) = self.runtime.upgrade() else {
            return;
        };
        let mut closed = runtime.closed_signal.subscribe();
        let response = tokio::select! {
            biased;
            _ = closed.wait_for(|v| *v) => return,
            _ = control.cancelled() => return,
            result = dispatch_control(&self.commands, &self.pending, value, Duration::from_secs(5), Some(control.clone())) => result,
        };
        let valid = response.is_ok_and(|response| {
            response["success"] == true && response["data"]["accepted"].is_boolean()
        });
        if !valid && control.check().is_ok() {
            runtime.fail_closed();
        }
    }
}

/// Neutral client file-I/O command handle. It never retains HostSession.
#[derive(Clone)]
pub(crate) struct FileIOCommands {
    commands: mpsc::Sender<Outbound>,
    pending: Pending,
    runtime: std::sync::Weak<HostRuntime>,
}
impl FileIOCommands {
    pub fn fail_closed(&self) {
        if let Some(runtime) = self.runtime.upgrade() {
            runtime.fail_closed();
        }
    }
    pub async fn respond(&self, value: Value, cancel: crate::file_io::FileIOCancellation) {
        let Some(runtime) = self.runtime.upgrade() else {
            return;
        };
        let mut closed = runtime.closed_signal.subscribe();
        let result = tokio::select! {
            biased;
            _ = closed.wait_for(|v| *v) => return,
            _ = cancel.cancelled() => return,
            result = dispatch_inner(&self.commands, &self.pending, value, Duration::from_secs(5), Some(CommandControl::FileIO(cancel.clone())), None) => result,
        };
        if !cancel.is_cancelled()
            && !result.is_ok_and(|r| r["success"] == true && r["data"]["accepted"].is_boolean())
        {
            runtime.fail_closed();
        }
    }
}

// Removing on drop also covers a cancelled HTTP request and a full command queue.
struct PendingRequest {
    id: String,
    pending: Pending,
}

impl Drop for PendingRequest {
    fn drop(&mut self) {
        self.pending
            .lock()
            .expect("pending requests")
            .remove(&self.id);
    }
}

#[cfg(test)]
async fn dispatch(
    commands: &mpsc::Sender<Outbound>,
    pending: &Pending,
    value: Value,
    timeout: Duration,
) -> Result<Value, String> {
    dispatch_control(commands, pending, value, timeout, None).await
}

async fn dispatch_control(
    commands: &mpsc::Sender<Outbound>,
    pending: &Pending,
    value: Value,
    timeout: Duration,
    control: Option<rpi_mcp_core::Control>,
) -> Result<Value, String> {
    dispatch_inner(
        commands,
        pending,
        value,
        timeout,
        control.map(CommandControl::Tools),
        None,
    )
    .await
}

async fn dispatch_inner(
    commands: &mpsc::Sender<Outbound>,
    pending: &Pending,
    value: Value,
    timeout: Duration,
    control: Option<CommandControl>,
    execution_state: Option<Arc<StdMutex<ExecutionAdmission>>>,
) -> Result<Value, String> {
    dispatch_when(
        commands,
        pending,
        value,
        timeout,
        control,
        execution_state,
        std::future::ready(Some(())),
    )
    .await?
    .ok_or_else(|| "native rpi command admission was declined".into())
}

async fn dispatch_when<G>(
    commands: &mpsc::Sender<Outbound>,
    pending: &Pending,
    mut value: Value,
    timeout: Duration,
    control: Option<CommandControl>,
    execution_state: Option<Arc<StdMutex<ExecutionAdmission>>>,
    admission: impl std::future::Future<Output = Option<G>>,
) -> Result<Option<Value>, String> {
    let original_id = value.get("id").cloned();
    let id = uuid::Uuid::new_v4().to_string();
    value["id"] = json!(id);
    if value["type"] == "file_io_response" && !crate::file_io::fits_payload(&value) {
        value
            .as_object_mut()
            .expect("file I/O frame")
            .remove("result");
        value["error"] =
            json!({"code":"too_large", "message":"client file I/O exceeds payload limit"});
    }
    let execution = match execution_state {
        Some(state) => ExecutionTicket::register(&state, &value)?,
        None => None,
    };
    let (reply, receive) = oneshot::channel();
    pending
        .lock()
        .expect("pending requests")
        .insert(id.clone(), reply);
    let _request = PendingRequest {
        id: id.clone(),
        pending: pending.clone(),
    };
    let response = tokio::time::timeout(timeout, async {
        let permit = commands
            .reserve()
            .await
            .map_err(|_| "native rpi host command channel closed".to_string())?;
        // Check policy after waiting for queue capacity. Commit the command
        // under the guard, then release it before awaiting the native reply.
        let Some(guard) = admission.await else {
            return Ok(None);
        };
        permit.send(Outbound {
            value,
            pending_id: Some(id),
            control: control.or_else(|| execution.clone().map(CommandControl::Execution)),
        });
        drop(guard);
        receive
            .await
            .map_err(|_| "native rpi host response channel closed".to_string())?
            .map(Some)
    })
    .await
    .map_err(|_| "native rpi host response timed out".to_string())??;
    let Some(mut response) = response else {
        return Ok(None);
    };
    if let Some(id) = original_id {
        response["id"] = id;
    } else if let Some(object) = response.as_object_mut() {
        object.remove("id");
    }
    Ok(Some(response))
}

async fn write_commands(
    mut stdin: impl AsyncWrite + Unpin,
    mut outbound: mpsc::Receiver<Outbound>,
    pending: Pending,
) -> Result<(), String> {
    while let Some(outbound) = outbound.recv().await {
        if outbound
            .pending_id
            .as_ref()
            .is_some_and(|id| !pending.lock().expect("pending requests").contains_key(id))
        {
            continue;
        }
        if outbound
            .control
            .as_ref()
            .is_some_and(CommandControl::cancelled)
        {
            continue;
        }
        let mut line = outbound.value.to_string().into_bytes();
        line.push(b'\n');
        stdin
            .write_all(&line)
            .await
            .map_err(|error| format!("failed to write rpi command: {error}"))?;
        stdin
            .flush()
            .await
            .map_err(|error| format!("failed to flush rpi command: {error}"))?;
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct HostSnapshot {
    pub ready: Value,
    pub status: String,
    pub last_error: Option<String>,
    pub latest_settlement: Option<Value>,
    /// Unix milliseconds of the most recent authoritative run settlement in
    /// this live host. `None` means no run has settled since it was opened.
    pub last_turn_ended_at: Option<u64>,
    pub pending_dialog: Option<Value>,
    pub pending_dialogs: Vec<Value>,
    pub title: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
    pub last_seq: u64,
}

pub(crate) struct HostListSnapshot {
    pub(crate) status: String,
    pub(crate) last_error: Option<String>,
    pub(crate) latest_settlement: Option<Value>,
    pub(crate) last_turn_ended_at: Option<u64>,
    pub(crate) title: Option<String>,
    pub(crate) updated_at: u64,
    pub(crate) last_seq: u64,
}

/// One projected event tagged with its session-local sequence number.
#[derive(Debug, Clone)]
pub struct BufferedEvent {
    pub seq: u64,
    pub value: Value,
}

pub(crate) enum ReplayError<E> {
    Gap,
    Projection(E),
}

/// Native launch settings independent of any client protocol.
#[derive(Clone, Debug)]
pub struct SessionOptions {
    pub executable: PathBuf,
    pub project: PathBuf,
    pub session_id: String,
    pub session_dir: Option<PathBuf>,
    pub saved_session: Option<PathBuf>,
    pub fork_source: Option<String>,
    pub timings_dir: PathBuf,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub permission_gate: bool,
    pub bypass: bool,
    /// None preserves legacy discovery; Some is an exact native startup.
    pub resources: Option<crate::resources::ResourceStartup>,
}

enum TransportStartError {
    Failed(String),
    AreaFlagUnsupported(String),
}

impl From<String> for TransportStartError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

impl From<&str> for TransportStartError {
    fn from(message: &str) -> Self {
        Self::Failed(message.to_owned())
    }
}

impl From<TransportStartError> for String {
    fn from(error: TransportStartError) -> Self {
        match error {
            TransportStartError::Failed(message)
            | TransportStartError::AreaFlagUnsupported(message) => message,
        }
    }
}

/// Why a session could not be safely retired without interrupting native work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdleCloseError {
    Busy,
    Unavailable(String),
}

impl std::fmt::Display for IdleCloseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => f.write_str("session is busy"),
            Self::Unavailable(reason) => write!(f, "idle session state unavailable: {reason}"),
        }
    }
}

impl std::error::Error for IdleCloseError {}

pub struct HostSession {
    child_owner: Option<child::NativeChild>,
    socket_eof: Option<Arc<AtomicBool>>,
    worker: Worker,
    shutdown_gate: Mutex<()>,
    ready: Value,
    event_epoch: uuid::Uuid,
    runtime: Arc<HostRuntime>,
    run_gate: Arc<Mutex<()>>,
    admission_gate: Arc<RwLock<()>>,
    retired: std::sync::atomic::AtomicBool,
    launch_options: Option<SessionOptions>,
    // Native --fork chooses its own destination; never bind its unused requested ID.
    fork_destination: OnceLock<String>,
    cancellation: tokio::sync::watch::Sender<u64>,
    writer_abort: StdMutex<Option<tokio::task::AbortHandle>>,
    commands: mpsc::Sender<Outbound>,
    external_config: Mutex<Option<crate::external_tools::Configuration>>,
    external_owner: StdMutex<Option<Arc<crate::external_tools::Bridge>>>,
    file_io_owner: StdMutex<Option<Arc<crate::file_io::FileIOService>>>,
    pub(crate) usage_gate: Mutex<()>,
    pub(crate) configuration_owner:
        Mutex<std::sync::Weak<crate::configuration::ConfigurationRuntime>>,
}

// Shared with the reader and finalizer, without retaining the owning session.
struct HostRuntime {
    execution: Arc<StdMutex<ExecutionAdmission>>,
    raw_events: broadcast::Sender<Value>,
    events: broadcast::Sender<BufferedEvent>,
    pending: Pending,
    state: Arc<RwLock<HostState>>,
    turn_end_observer: tokio::sync::watch::Receiver<TurnEndObservation>,
    history: Arc<Mutex<ReplayHistory>>,
    seq: Arc<AtomicU64>,
    timings: StdMutex<Option<crate::timing::ToolTimings>>,
    closed: Mutex<bool>,
    closed_signal: tokio::sync::watch::Sender<bool>,
    external_bridge: StdMutex<std::sync::Weak<crate::external_tools::Bridge>>,
    file_io_bridge: StdMutex<std::sync::Weak<crate::file_io::FileIOService>>,
}

impl HostRuntime {
    fn file_io(&self) -> Option<Arc<crate::file_io::FileIOService>> {
        self.file_io_bridge
            .lock()
            .expect("file I/O bridge")
            .upgrade()
    }

    fn route_file_io(&self, value: &Value) -> Result<(), ()> {
        if let Some(service) = self.file_io() {
            return service.route(value);
        }
        if value["type"] == "file_io_request" {
            return Err(());
        }
        Ok(())
    }

    fn bridge(&self) -> Option<Arc<crate::external_tools::Bridge>> {
        self.external_bridge
            .lock()
            .expect("external bridge")
            .upgrade()
    }

    fn route_external(&self, value: &Value) -> Result<(), ()> {
        if let Some(bridge) = self.bridge() {
            return bridge.route(value);
        }
        if value["type"] == "external_tool_request" {
            return Err(());
        }
        Ok(())
    }

    fn fail_closed(self: &Arc<Self>) {
        self.closed_signal.send_replace(true);
        if let Some(service) = self.file_io() {
            service.close();
        }
        if let Some(bridge) = self.bridge() {
            bridge.close();
        }
        self.fail_pending();
        let runtime = self.clone();
        tokio::spawn(async move {
            runtime.finish().await;
        });
    }

    async fn terminate(self: Arc<Self>, worker: Worker) {
        let mut worker = worker.lock().await;
        if let Some(task) = worker.as_mut() {
            task.abort();
            let _ = task.await;
        }
        worker.take();
        self.finish().await;
        if let Some(service) = self.file_io() {
            service.join().await;
        }
        if let Some(bridge) = self.bridge() {
            bridge.join().await;
        }
    }

    async fn finish(&self) {
        self.closed_signal.send_replace(true);
        if let Some(service) = self.file_io() {
            service.close();
        }
        if let Some(bridge) = self.bridge() {
            bridge.close();
        }
        let mut closed = self.closed.lock().await;
        if *closed {
            return;
        }
        self.finish_timings();
        publish(
            &self.events,
            &self.history,
            &self.state,
            &self.seq,
            json!({"type":"host_closed"}),
        )
        .await;
        *closed = true;
        self.closed_signal.send_replace(true);
        let _ = self.raw_events.send(json!({"type":"host_closed"}));
        self.fail_pending();
    }

    fn finish_timings(&self) {
        if let Some(timings) = self.timings.lock().expect("tool timings").as_mut() {
            timings.finish_active();
        }
    }

    fn fail_pending(&self) {
        for (_, reply) in self.pending.lock().expect("pending requests").drain() {
            let _ = reply.send(Err("native rpi host closed".into()));
        }
    }
}

struct ExternalConfigurationGuard {
    runtime: Arc<HostRuntime>,
    armed: bool,
}
impl Drop for ExternalConfigurationGuard {
    fn drop(&mut self) {
        if self.armed {
            self.runtime.fail_closed();
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TurnEndObservation {
    pub ended_at: Option<u64>,
    pub closed: bool,
}

#[derive(Debug)]
struct HostState {
    live_message: crate::message::LiveMessageProjection,
    status: String,
    last_error: Option<String>,
    latest_settlement: Option<Value>,
    turn_end: tokio::sync::watch::Sender<TurnEndObservation>,
    pending_dialogs: Vec<Value>,
    resource_unsettled: bool,
    title: Option<String>,
    created_at: u64,
    updated_at: u64,
    last_seq: u64,
}

impl HostSession {
    pub(crate) fn closed_receiver(&self) -> tokio::sync::watch::Receiver<bool> {
        self.runtime.closed_signal.subscribe()
    }

    /// Compatibility wrapper for explicit stdio configuration.
    pub async fn configure_stdio_tools(
        &self,
        servers: Vec<crate::external_tools::StdioToolServer>,
        cwd: PathBuf,
        scope: String,
    ) -> Result<(), String> {
        self.configure_tools(
            servers
                .into_iter()
                .map(crate::external_tools::ToolServer::Stdio)
                .collect(),
            cwd,
            scope,
        )
        .await
    }

    /// Configure one explicit, session-owned tool catalog while idle.
    /// A live session cannot switch configurations: close/reopen it instead.
    pub async fn configure_tools(
        &self,
        servers: Vec<crate::external_tools::ToolServer>,
        cwd: PathBuf,
        scope: String,
    ) -> Result<(), String> {
        let _lease = self.try_run_lease()?;
        let mut configured = self.external_config.lock().await;
        self.ensure_running().await?;
        let mut configuration = crate::external_tools::Configuration {
            servers,
            cwd,
            scope,
        };
        // Keep initial empty configuration compatible with legacy callers/hosts.
        // Validation is pure and runs before canonical live comparison.
        if !configuration.servers.is_empty() {
            configuration.canonicalize()?;
        }
        if let Some(previous) = configured.as_ref() {
            return if previous == &configuration {
                Ok(())
            } else {
                Err("external tool configuration changed; close and reopen the session".into())
            };
        }
        if configuration.servers.is_empty() {
            *configured = Some(configuration);
            return Ok(());
        }
        if !self.supports_command("configure_external_tools")
            || !self.supports_command("external_tool_response")
            || !self.supports_event("external_tool_request")
            || !self.supports_event("external_tool_request_closed")
        {
            return Err("native host does not support external tools".into());
        }
        let mut closed = self.runtime.closed_signal.subscribe();
        let mut cancellation = self.cancellation.subscribe();
        let mut candidate = crate::external_tools::Candidate::start(configuration.clone())?;
        let catalog = tokio::select! {
            biased;
            _ = closed.wait_for(|v| *v) => return Err("native host closed during tool discovery".into()),
            _ = cancellation.changed() => return Err("external tool configuration cancelled".into()),
            result = candidate.discover() => result?,
        };
        self.install_tool_catalog(candidate, catalog, cancellation)
            .await?;
        *configured = Some(configuration);
        Ok(())
    }

    async fn install_tool_catalog(
        &self,
        candidate: crate::external_tools::Candidate,
        catalog: crate::external_tools::Catalog,
        mut cancellation: tokio::sync::watch::Receiver<u64>,
    ) -> Result<(), String> {
        let mut closed = self.runtime.closed_signal.subscribe();
        // Once sent, cancellation cannot prove whether native committed. Fail
        // the connection closed rather than leaving definitions without an owner.
        let mut transaction = ExternalConfigurationGuard {
            runtime: self.runtime.clone(),
            armed: true,
        };
        let response = tokio::select! {
            biased;
            _ = closed.wait_for(|v| *v) => return Err("native host closed during tool configuration".into()),
            _ = cancellation.changed() => return Err("external tool configuration cancelled".into()),
            result = self.send_timeout(json!({"type":"configure_external_tools","tools":catalog.definitions}), Duration::from_secs(15)) => result.map_err(|_| "native tool configuration failed")?,
        };
        if response["success"] != true {
            // Only an explicit rejection proves that native changed nothing.
            // Do not echo validation errors containing server-controlled data.
            transaction.armed = response["success"] != false;
            return Err("native tool configuration rejected".into());
        }
        let expected: Vec<Value> = catalog
            .definitions
            .iter()
            .map(|tool| tool["name"].clone())
            .collect();
        if response["data"]["tools"] != json!(expected) {
            return Err("native tool configuration acknowledgement is invalid".into());
        }
        self.ensure_running().await?;
        let owner = candidate.install(
            catalog,
            BridgeCommands {
                commands: self.commands.clone(),
                pending: self.runtime.pending.clone(),
                runtime: Arc::downgrade(&self.runtime),
            },
        );
        let mut routing = self
            .runtime
            .external_bridge
            .lock()
            .expect("external bridge");
        if *self.runtime.closed_signal.borrow() {
            return Err("native host closed during tool configuration".into());
        }
        *routing = crate::external_tools::Bridge::downgrade(&owner);
        *self.external_owner.lock().expect("external owner") = Some(owner);
        transaction.armed = false;
        Ok(())
    }

    /// Install immutable client file authority while idle. The handler must not
    /// retain this session. Changed authority requires closing/reopening it.
    /// Once native registration is attempted, every failure/caller cancellation
    /// fails the host closed because configuration commit can be ambiguous.
    pub async fn configure_file_io(
        &self,
        capabilities: crate::file_io::FileIOCapabilities,
        handler: Arc<dyn crate::file_io::FileIOHandler>,
    ) -> Result<(), String> {
        let _lease = self.try_run_lease()?;
        self.ensure_running().await?;
        if let Some(owner) = self.file_io_owner.lock().expect("file I/O owner").as_ref() {
            return if owner.matches(capabilities, &handler) {
                Ok(())
            } else {
                Err("file I/O configuration changed; close and reopen the session".into())
            };
        }
        if !crate::file_io::supports_profile(&self.ready["fileIO"])
            || !self.supports_command("configure_file_io")
            || !self.supports_command("file_io_response")
            || !self.supports_event("file_io_request")
            || !self.supports_event("file_io_request_closed")
        {
            return Err("native host does not support client file I/O".into());
        }
        let mut closed = self.runtime.closed_signal.subscribe();
        let mut cancellation = self.cancellation.subscribe();
        let mut transaction = ExternalConfigurationGuard {
            runtime: self.runtime.clone(),
            armed: true,
        };
        let response = tokio::select! {
            biased;
            _ = closed.wait_for(|v| *v) => return Err("native host closed during file I/O configuration".into()),
            _ = cancellation.changed() => return Err("file I/O configuration cancelled".into()),
            response = self.send_timeout(json!({"type":"configure_file_io", "readText":capabilities.read_text, "writeText":capabilities.write_text}), Duration::from_secs(5)) => response?,
        };
        if response["success"] != true {
            return Err("native file I/O configuration rejected".into());
        }
        self.ensure_running().await?;
        let owner = crate::file_io::FileIOService::start(
            capabilities,
            handler,
            FileIOCommands {
                commands: self.commands.clone(),
                pending: self.runtime.pending.clone(),
                runtime: Arc::downgrade(&self.runtime),
            },
        );
        let mut routing = self.runtime.file_io_bridge.lock().expect("file I/O bridge");
        if *self.runtime.closed_signal.borrow() {
            return Err("native host closed during file I/O configuration".into());
        }
        *routing = Arc::downgrade(&owner);
        *self.file_io_owner.lock().expect("file I/O owner") = Some(owner);
        transaction.armed = false;
        Ok(())
    }

    /// Start a native host for a durable session id.
    ///
    /// `--session-id` makes the id authoritative instead of letting the child
    /// mint one, so a bridge restart can reopen the same transcript.
    pub async fn spawn(
        rpi_bin: PathBuf,
        project: PathBuf,
        session_dir: Option<PathBuf>,
        session_id: &str,
        timings_dir: PathBuf,
    ) -> Result<Arc<Self>, String> {
        Self::spawn_with_fork(rpi_bin, project, session_dir, session_id, None, timings_dir).await
    }

    /// Start a new native session by forking an existing durable session.
    pub async fn spawn_fork(
        rpi_bin: PathBuf,
        project: PathBuf,
        session_dir: Option<PathBuf>,
        requested_id: &str,
        source_id: &str,
        timings_dir: PathBuf,
    ) -> Result<Arc<Self>, String> {
        Self::spawn_with_fork(
            rpi_bin,
            project,
            session_dir,
            requested_id,
            Some(source_id),
            timings_dir,
        )
        .await
    }

    async fn spawn_with_fork(
        rpi_bin: PathBuf,
        project: PathBuf,
        session_dir: Option<PathBuf>,
        session_id: &str,
        fork_source: Option<&str>,
        timings_dir: PathBuf,
    ) -> Result<Arc<Self>, String> {
        Self::spawn_options(SessionOptions {
            executable: rpi_bin,
            project,
            session_id: session_id.to_owned(),
            session_dir,
            saved_session: None,
            fork_source: fork_source.map(str::to_owned),
            timings_dir,
            model: None,
            provider: None,
            permission_gate: false,
            bypass: false,
            resources: None,
        })
        .await
    }

    pub async fn spawn_options(options: SessionOptions) -> Result<Arc<Self>, String> {
        Self::spawn_options_with_fork_cut(options, None).await
    }

    /// Start a session and, for a fork launch, cut the new branch at `entry`.
    ///
    /// This is a separate entry point instead of two more `SessionOptions`
    /// fields: `SessionOptions` is public and re-exported, so a new required
    /// field breaks `cargo package` for every already-published dependent
    /// (`rpi-mcp-server` verifies its tarball against the released
    /// `rpi-extcore` from the registry).
    pub async fn spawn_options_with_fork_cut(
        options: SessionOptions,
        fork_cut: Option<&str>,
    ) -> Result<Arc<Self>, String> {
        let reopening = options.saved_session.is_some();
        Self::spawn_transport(options, fork_cut, None, reopening)
            .await
            .map_err(Into::into)
    }

    pub(crate) async fn reopen_options(options: SessionOptions) -> Result<Arc<Self>, String> {
        Self::spawn_transport(options, None, None, true)
            .await
            .map_err(Into::into)
    }

    #[cfg(unix)]
    pub(crate) async fn connect_local_socket(
        options: SessionOptions,
        fork_cut: Option<&str>,
        path: &std::path::Path,
    ) -> Result<Arc<Self>, String> {
        let guard = startup::LaunchGuard::acquire(&options)?;
        let resource_file = resources::StartupFile::prepare(&options).await?;
        let (reader, writer, ready) =
            local_socket::open(path, &options, fork_cut, resource_file.as_ref()).await?;
        Self::start_rpc(options, ready, reader, writer, None, Some(guard)).await
    }

    pub(crate) async fn attach_area(
        executable: PathBuf,
        project: PathBuf,
        timings_dir: PathBuf,
        area: &str,
    ) -> Result<Arc<Self>, String> {
        let options = SessionOptions {
            executable,
            project,
            session_id: String::new(),
            session_dir: None,
            saved_session: None,
            fork_source: None,
            timings_dir,
            model: None,
            provider: None,
            permission_gate: false,
            bypass: false,
            resources: None,
        };
        match Self::spawn_transport(options.clone(), None, Some((area, "--native-host")), false)
            .await
        {
            Err(TransportStartError::AreaFlagUnsupported(_)) => {
                Self::spawn_transport(options, None, Some((area, "--host")), false)
                    .await
                    .map_err(Into::into)
            }
            result => result.map_err(Into::into),
        }
    }

    async fn spawn_transport(
        mut options: SessionOptions,
        fork_cut: Option<&str>,
        area: Option<(&str, &str)>,
        reopening: bool,
    ) -> Result<Arc<Self>, TransportStartError> {
        let launch_guard = if area.is_none() {
            Some(startup::LaunchGuard::acquire(&options)?)
        } else {
            None
        };
        let resource_file = resources::StartupFile::prepare(&options).await?;
        let mut command = crate::process::background_command(&options.executable);
        if let Some((name, flag)) = area {
            if name.is_empty() {
                command.arg(flag);
            } else {
                command.arg(format!("{flag}={name}"));
            }
        }
        command.arg("--mode").arg("rpc");
        // Declare support per child, never via a process-global environment
        // mutation. Old native ignores this and advertises legacy semantics;
        // new native emits correlated autonomous settlements only on opt-in.
        command.env("RPI_RPC_EXECUTION_LIFECYCLE", "correlated-v1");
        if let Some(file) = &resource_file {
            command.arg(file.flag).arg(&file.path);
        }
        if area.is_some() {
            // The area owns Session selection and all execution settings.
        } else if let Some(path) = &options.saved_session {
            command.arg("--session").arg(path);
        } else if let Some(source) = &options.fork_source {
            command.arg("--fork").arg(source);
            if let Some(entry) = fork_cut {
                // `at` includes the selected message, matching a message-level
                // fork action that must keep the assistant reply it started from.
                command.arg("--fork-entry").arg(entry);
                command.arg("--fork-position").arg("at");
            }
        } else {
            command.arg("--session-id").arg(&options.session_id);
        }
        if let Some(directory) = &options.session_dir {
            command.arg("--session-dir").arg(directory);
        }
        if let Some(model) = &options.model {
            command.arg("--model").arg(model);
        }
        if let Some(provider) = &options.provider {
            command.arg("--provider").arg(provider);
        }
        crate::process::configure_permission_gate(
            &mut command,
            options.bypass,
            !options.permission_gate,
        );
        let rpi_bin = &options.executable;
        command
            .current_dir(&options.project)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        #[cfg(windows)]
        let stderr = {
            // Tokio's conversion of a standard Windows pipe still uses
            // blocking reads. Use an overlapped server pipe for cancellation.
            let (writer, reader) = startup::windows_stderr_pipe()
                .await
                .map_err(|e| format!("failed to create native stderr pipe: {e}"))?;
            command.stderr(writer);
            reader
        };
        let mut child = rpi_mcp_core::ProcessTree::spawn(&mut command.into_std())
            .map_err(|error| format!("failed to start {}: {error}", rpi_bin.display()))?;
        let stdin = tokio::process::ChildStdin::from_std(
            child
                .child_mut()
                .stdin
                .take()
                .ok_or("rpi host stdin unavailable")?,
        )
        .map_err(|e| e.to_string())?;
        let stdout = tokio::process::ChildStdout::from_std(
            child
                .child_mut()
                .stdout
                .take()
                .ok_or("rpi host stdout unavailable")?,
        )
        .map_err(|e| e.to_string())?;
        #[cfg(not(windows))]
        let stderr = tokio::process::ChildStderr::from_std(
            child
                .child_mut()
                .stderr
                .take()
                .ok_or("rpi host stderr unavailable")?,
        )
        .map_err(|e| e.to_string())?;
        let child_owner = child::NativeChild::start(child, launch_guard);
        let diagnostics = startup::StderrCapture::start(stderr, child_owner.exit_signal());
        let mut reader = BufReader::new(stdout);
        // A saved journal may need a full replay to initialize its indexes.
        // Keep new-child startup bounded separately from saved restore and area creation.
        let timeout = if area.is_some() {
            Duration::from_secs(120)
        } else if reopening {
            Duration::from_secs(60)
        } else {
            Duration::from_secs(15)
        };
        let mut ready = match read_ready(&mut reader, timeout).await {
            Ok(ready) => ready,
            Err(error) => return Err(diagnostics.failure(error, &child_owner).await.into()),
        };
        if let Some((_, flag)) = area {
            // Old native CLI versions may ignore an unknown flag and start
            // ordinary RPC. Only retry after confirming that child has stopped.
            if ready.get("sharedHostArea").is_none() {
                let (message, stopped) = diagnostics
                    .failure_with_cleanup(
                        format!("the configured native rpi did not attach an area with `rpi {flag}`; upgrade it, or start Web without --host-area"),
                        &child_owner,
                    )
                    .await;
                return Err(if stopped {
                    TransportStartError::AreaFlagUnsupported(message)
                } else {
                    message.into()
                });
            }
            let Some(id) = ready["sessionId"]
                .as_str()
                .filter(|id| uuid::Uuid::parse_str(id).is_ok())
            else {
                return Err(diagnostics
                    .failure(
                        "native area bridge did not report a Session id".into(),
                        &child_owner,
                    )
                    .await
                    .into());
            };
            if ready["hostId"]
                .as_str()
                .and_then(|id| uuid::Uuid::parse_str(id).ok())
                .is_none()
            {
                return Err(diagnostics
                    .failure(
                        "native area bridge did not report a Host id".into(),
                        &child_owner,
                    )
                    .await
                    .into());
            }
            if !ready["sharedHostArea"]
                .as_str()
                .is_some_and(|name| !name.is_empty())
            {
                return Err(diagnostics
                    .failure(
                        "native area bridge did not report an area name".into(),
                        &child_owner,
                    )
                    .await
                    .into());
            }
            options.session_id = id.into();
            let transcript_path = ready
                .as_object_mut()
                .and_then(|value| value.remove("sessionPath"));
            options.session_dir = transcript_path
                .as_ref()
                .and_then(Value::as_str)
                .map(std::path::Path::new)
                .filter(|path| {
                    path.is_absolute()
                        && path.file_name().and_then(|name| name.to_str())
                            == Some(&format!("{}.jsonl", options.session_id))
                })
                .and_then(|path| path.parent())
                .map(std::path::Path::to_owned);
            if options.session_dir.is_none() {
                return Err(diagnostics
                    .failure(
                        "native area bridge did not report its transcript path".into(),
                        &child_owner,
                    )
                    .await
                    .into());
            }
        }
        Self::start_rpc(options, ready, reader, stdin, Some(child_owner), None)
            .await
            .map_err(Into::into)
    }

    async fn start_rpc(
        launch_options: SessionOptions,
        ready: Value,
        reader: impl AsyncBufRead + Unpin + Send + 'static,
        stdin: impl AsyncWrite + Unpin + Send + 'static,
        child_owner: Option<child::NativeChild>,
        socket_guard: Option<startup::LaunchGuard>,
    ) -> Result<Arc<Self>, String> {
        let session_id = &launch_options.session_id;
        let mut timings =
            crate::timing::ToolTimings::load(launch_options.timings_dir.join(format!(
                "{}.json",
                launch_options.fork_source.as_deref().unwrap_or(session_id)
            )))?;
        timings.set_session(session_id);

        let (raw_events, _) = broadcast::channel(16_384);
        let (events, _) = broadcast::channel(512);
        let (commands, outbound) = mpsc::channel::<Outbound>(32);
        let pending: Pending = Arc::new(StdMutex::new(HashMap::new()));
        let created_at = now_ms();
        let (turn_end, turn_end_observer) =
            tokio::sync::watch::channel(TurnEndObservation::default());
        let state = Arc::new(RwLock::new(HostState {
            live_message: Default::default(),
            status: "ready".into(),
            last_error: None,
            latest_settlement: None,
            turn_end,
            pending_dialogs: Vec::new(),
            resource_unsettled: false,
            title: None,
            created_at,
            updated_at: created_at,
            last_seq: 0,
        }));
        let history: Arc<Mutex<ReplayHistory>> = Arc::new(Mutex::new(ReplayHistory::default()));
        let seq = Arc::new(AtomicU64::new(0));
        let runtime = Arc::new(HostRuntime {
            execution: Arc::new(StdMutex::new(ExecutionAdmission::from_ready(&ready))),
            raw_events: raw_events.clone(),
            events: events.clone(),
            pending: pending.clone(),
            state: state.clone(),
            turn_end_observer,
            history: history.clone(),
            seq: seq.clone(),
            timings: StdMutex::new(Some(timings)),
            closed: Mutex::new(false),
            closed_signal: tokio::sync::watch::channel(false).0,
            external_bridge: StdMutex::new(std::sync::Weak::new()),
            file_io_bridge: StdMutex::new(std::sync::Weak::new()),
        });
        let child_signals = child_owner
            .as_ref()
            .map(|child| (child.stop_signal(), child.exit_signal()));
        let socket_eof = socket_guard
            .as_ref()
            .map(|_| Arc::new(AtomicBool::new(false)));
        let session = Arc::new(Self {
            event_epoch: uuid::Uuid::new_v4(),
            child_owner,
            socket_eof: socket_eof.clone(),
            worker: Arc::new(Mutex::new(None)),
            shutdown_gate: Mutex::new(()),
            ready: ready.clone(),
            runtime: runtime.clone(),
            run_gate: Arc::new(Mutex::new(())),
            admission_gate: Arc::new(RwLock::new(())),
            retired: std::sync::atomic::AtomicBool::new(false),
            launch_options: Some(launch_options.clone()),
            fork_destination: OnceLock::new(),
            cancellation: tokio::sync::watch::channel(0).0,
            writer_abort: StdMutex::new(None),
            commands,
            external_config: Mutex::new(None),
            external_owner: StdMutex::new(None),
            file_io_owner: StdMutex::new(None),
            usage_gate: Mutex::new(()),
            configuration_owner: Mutex::new(std::sync::Weak::new()),
        });

        let pending_writer = pending.clone();
        let (writer_failed, mut writer_failure) = oneshot::channel();
        let writer = tokio::spawn(async move {
            if let Err(error) = write_commands(stdin, outbound, pending_writer).await {
                let _ = writer_failed.send(error);
            }
        });

        *session.writer_abort.lock().expect("writer abort") = Some(writer.abort_handle());
        let pending_reader = pending.clone();
        let events_reader = events.clone();
        let state_reader = state.clone();
        let history_reader = history.clone();
        let seq_reader = seq.clone();
        let worker = tokio::spawn(async move {
            let _socket_guard = socket_guard;
            let mut closed = runtime.closed_signal.subscribe();
            let mut lines = reader.lines();
            let mut writer_done = false;
            loop {
                let line = tokio::select! {
                    _ = async { let _ = closed.wait_for(|v| *v).await; }, if !writer_done => {
                        if socket_eof.is_none() {
                            break;
                        }
                        writer.abort();
                        writer_done = true;
                        continue;
                    }
                    failure = &mut writer_failure, if !writer_done => {
                        if let Ok(error) = failure {
                            publish(&events_reader, &history_reader, &state_reader, &seq_reader,
                                json!({"type":"host_error","error":error})).await;
                        }
                        if socket_eof.is_none() {
                            break;
                        }
                        // Closing the write half requests native retirement. Read
                        // through EOF to observe completion before reopening.
                        writer_done = true;
                        continue;
                    }
                    line = lines.next_line() => match line {
                        Ok(Some(line)) => line,
                        Ok(None) => {
                            if let Some(eof) = &socket_eof {
                                eof.store(true, Ordering::Release);
                            }
                            break;
                        }
                        Err(_) => break,
                    }
                };
                let draining = writer_done || *closed.borrow();
                if draining && socket_eof.is_none() {
                    continue;
                }
                let Ok(mut value) = serde_json::from_str::<Value>(&line) else {
                    if draining {
                        continue;
                    }
                    publish(
                        &events_reader,
                        &history_reader,
                        &state_reader,
                        &seq_reader,
                        json!({"type":"host_error","error":"invalid JSON frame"}),
                    )
                    .await;
                    continue;
                };
                if !draining
                    && (runtime.route_external(&value).is_err()
                        || runtime.route_file_io(&value).is_err())
                {
                    if socket_eof.is_none() {
                        break;
                    }
                    runtime.fail_closed();
                    continue;
                }
                let execution_projection = runtime
                    .execution
                    .lock()
                    .expect("execution admission")
                    .observe(&value);
                let _finalization = if draining {
                    // A local Host can finish accepted work after our write
                    // half closes. Keep observing execution correlation, but
                    // publish only authoritative settlements before EOF.
                    if value["type"] != "agent_settled"
                        || execution_projection.is_some_and(|projection| !projection.settlement)
                    {
                        continue;
                    }
                    let finished = runtime.closed.lock().await;
                    if *finished {
                        continue;
                    }
                    Some(finished)
                } else {
                    None
                };
                if value["type"] == "response" {
                    runtime
                        .timings
                        .lock()
                        .expect("tool timings")
                        .as_mut()
                        .unwrap()
                        .response(&mut value);
                    let _ = raw_events.send(value.clone());
                    if value["success"] == true
                        && value["data"]["accepted"] == true
                        && matches!(
                            value["command"].as_str(),
                            Some("prompt" | "compact" | "resume_pending")
                        )
                    {
                        publish_with_execution(
                            &events_reader,
                            &history_reader,
                            &state_reader,
                            &seq_reader,
                            json!({"type":"operation_accepted", "command":value["command"]}),
                            execution_projection,
                        )
                        .await;
                    }
                    let key = value.get("id").and_then(Value::as_str).unwrap_or_default();
                    if let Some(reply) =
                        pending_reader.lock().expect("pending requests").remove(key)
                    {
                        let _ = reply.send(Ok(value));
                    }
                } else {
                    runtime
                        .timings
                        .lock()
                        .expect("tool timings")
                        .as_mut()
                        .unwrap()
                        .event(&mut value);
                    let _ = raw_events.send(value.clone());
                    publish_with_execution(
                        &events_reader,
                        &history_reader,
                        &state_reader,
                        &seq_reader,
                        value,
                        execution_projection,
                    )
                    .await;
                }
            }
            // A separate finalizer survives cancellation of the reader task.
            let finish = tokio::spawn(async move { runtime.finish().await });
            let _ = finish.await;
            writer.abort();
            let _ = writer.await;
            if let Some((stop, exit)) = child_signals {
                stop.send_replace(true);
                let _ = child::NativeChild::wait_checked(exit).await;
            }
        });

        *session.worker.lock().await = Some(worker);
        if let Some(startup) = &launch_options.resources {
            let verified = async {
                let observation = session.resource_state().await.map_err(|e| e.to_string())?;
                let target = match startup {
                    crate::resources::ResourceStartup::Exact(target) => target,
                    crate::resources::ResourceStartup::Transition(request) => {
                        if observation.binding.operation_id.as_deref()
                            != Some(&request.operation_id)
                        {
                            return Err("native resource operation association differs".to_string());
                        }
                        &request.target
                    }
                };
                let expected_id = if launch_options.fork_source.is_some() {
                    observation.session_id.as_str()
                } else {
                    session_id
                };
                observation
                    .verify(expected_id, target)
                    .map_err(|e| e.to_string())
            }
            .await;
            if let Err(error) = verified {
                session.shutdown().await;
                return Err(error);
            }
        }
        Ok(session)
    }

    async fn ensure_running(&self) -> Result<(), String> {
        if self.retired.load(Ordering::Acquire) {
            return Err(
                "native host retired for resource configuration; reopen through Service".into(),
            );
        }
        if *self.runtime.closed_signal.borrow()
            || self.runtime.state.read().await.status == "closed"
        {
            Err("rpi backend stopped; restart the connection to restore saved history".into())
        } else {
            Ok(())
        }
    }

    pub fn try_run_lease(&self) -> Result<tokio::sync::OwnedMutexGuard<()>, String> {
        if self.retired.load(Ordering::Acquire) {
            return Err("native host retired".into());
        }
        self.run_gate
            .clone()
            .try_lock_owned()
            .map_err(|_| "a prompt is already running".into())
    }
    pub async fn begin_prompt(&self, message: String) -> Result<crate::run::PromptRun, String> {
        self.begin_operation(crate::run::RunKind::Prompt, json!({"message":message}))
            .await
    }

    /// Ordered plain text/image prompt. Never falls back to legacy text or
    /// strips images when the native profile is missing/incompatible.
    pub async fn begin_prompt_content(
        &self,
        content: crate::prompt::PromptContent,
    ) -> Result<crate::run::PromptRun, String> {
        crate::prompt::PromptProfile::from_ready(&self.ready["promptContent"])?;
        self.begin_operation(
            crate::run::RunKind::Prompt,
            json!({"contentBlocks":content}),
        )
        .await
    }

    /// Exact native committed message-ID semantics, not inferred from version.
    pub fn supports_message_ids(&self) -> bool {
        self.ready["semantics"]["messageIds"] == "sessionEntryId-v1"
    }

    /// Compact using the same subscription, lease and cancellation as a prompt.
    pub async fn begin_compaction(
        &self,
        instructions: Option<String>,
    ) -> Result<crate::run::PromptRun, String> {
        if !self.supports_command("compact") {
            return Err("native host does not support compact".into());
        }
        let mut command = json!({});
        if let Some(instructions) = instructions {
            command["customInstructions"] = json!(instructions);
        }
        self.begin_operation(crate::run::RunKind::Compact, command)
            .await
    }

    async fn begin_operation(
        &self,
        kind: crate::run::RunKind,
        mut command: Value,
    ) -> Result<crate::run::PromptRun, String> {
        let lease = self.try_run_lease()?;
        let events = self.subscribe_raw();
        let cancellation = self.cancellation.subscribe();
        let id = json!(uuid::Uuid::new_v4().to_string());
        command["type"] = json!(kind.command());
        command["id"] = id.clone();
        if command.get("contentBlocks").is_some() {
            crate::prompt::PromptProfile::from_ready(&self.ready["promptContent"])?
                .validate_command(&command)?;
        }
        self.notify(command).await?;
        let mut run = crate::run::PromptRun::new(events, cancellation, id, kind, lease);
        run.tracker.require_message_ids(self.supports_message_ids());
        run.tracker.require_execution_identity(
            self.ready["semantics"]["executionLifecycle"] == "correlated-v1",
        );
        Ok(run)
    }
    pub async fn abort_run(&self) -> Result<(), String> {
        if let Some(service) = self.runtime.file_io() {
            service.cancel_calls();
        }
        if let Some(bridge) = self.runtime.bridge() {
            bridge.cancel_calls();
        }
        self.cancellation
            .send_modify(|generation| *generation = generation.wrapping_add(1));
        self.notify(json!({"type":"abort"})).await
    }

    pub fn subscribe_raw(&self) -> broadcast::Receiver<Value> {
        self.runtime.raw_events.subscribe()
    }

    pub async fn notify(&self, mut value: Value) -> Result<(), String> {
        let _admission = self.admission_gate.read().await;
        self.ensure_running().await?;
        if matches!(
            value["type"].as_str(),
            Some("prompt" | "compact" | "resume_pending")
        ) && !value["id"].is_string()
        {
            value["id"] = json!(uuid::Uuid::new_v4().to_string());
        }
        let mut execution = ExecutionTicket::register(&self.runtime.execution, &value)?;
        self.commands
            .send(Outbound {
                value,
                pending_id: None,
                control: execution.clone().map(CommandControl::Execution),
            })
            .await
            .map_err(|_| "native rpi host command channel closed".to_string())?;
        if let Some(ticket) = &mut execution {
            ticket.retain_queued();
        }
        Ok(())
    }

    pub async fn terminate(&self) {
        if self.socket_eof.is_some() {
            let _ = self.await_resource_exit().await;
            return;
        }
        let _guard = self.shutdown_gate.lock().await;
        self.terminate_worker().await;
        if let Some(child) = &self.child_owner {
            let _ = child.stop_checked().await;
        }
    }

    async fn terminate_worker(&self) {
        if let Some(service) = self.runtime.file_io() {
            service.close();
        }
        if let Some(bridge) = self.runtime.bridge() {
            bridge.close();
        }
        self.cancellation
            .send_modify(|generation| *generation = generation.wrapping_add(1));
        if let Some(abort) = self.writer_abort.lock().expect("writer abort").take() {
            abort.abort();
        }
        // This cleanup owns the join handle even if its caller is cancelled.
        // The shared worker lock also serializes concurrent cleanup attempts.
        let _ = tokio::spawn(self.runtime.clone().terminate(self.worker.clone())).await;
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_connection(
        stdin: impl AsyncWrite + Unpin + Send + 'static,
        capacity: usize,
    ) -> (Arc<Self>, TestEvents) {
        Self::test_connection_with_ready(
            stdin,
            capacity,
            json!({
                "type": "ready",
                "protocol": "rpi",
                "supportedCommands": ["get_session_branch", "append_entry", "execute_command"]
            }),
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_connection_with_ready(
        stdin: impl AsyncWrite + Unpin + Send + 'static,
        capacity: usize,
        ready: Value,
    ) -> (Arc<Self>, TestEvents) {
        let (commands, outbound) = mpsc::channel(32);
        let pending: Pending = Arc::new(StdMutex::new(HashMap::new()));
        let (raw_events, _) = broadcast::channel(capacity);
        let execution = ExecutionAdmission::from_ready(&ready);
        let (turn_end, turn_end_observer) =
            tokio::sync::watch::channel(TurnEndObservation::default());
        let session = Arc::new(Self {
            event_epoch: uuid::Uuid::new_v4(),
            child_owner: None,
            socket_eof: None,
            worker: Arc::new(Mutex::new(None)),
            shutdown_gate: Mutex::new(()),
            ready,
            run_gate: Arc::new(Mutex::new(())),
            admission_gate: Arc::new(RwLock::new(())),
            retired: std::sync::atomic::AtomicBool::new(false),
            launch_options: None,
            fork_destination: OnceLock::new(),
            cancellation: tokio::sync::watch::channel(0).0,
            writer_abort: StdMutex::new(None),
            commands,
            external_config: Mutex::new(None),
            external_owner: StdMutex::new(None),
            file_io_owner: StdMutex::new(None),
            usage_gate: Mutex::new(()),
            configuration_owner: Mutex::new(std::sync::Weak::new()),
            runtime: Arc::new(HostRuntime {
                execution: Arc::new(StdMutex::new(execution)),
                raw_events,
                events: broadcast::channel(capacity).0,
                pending,
                state: Arc::new(RwLock::new(HostState {
                    live_message: Default::default(),
                    status: "ready".into(),
                    last_error: None,
                    latest_settlement: None,
                    turn_end,
                    pending_dialogs: vec![],
                    resource_unsettled: false,
                    title: None,
                    created_at: 0,
                    updated_at: 0,
                    last_seq: 0,
                })),
                turn_end_observer,
                history: Arc::new(Mutex::new(ReplayHistory::default())),
                seq: Arc::new(AtomicU64::new(0)),
                timings: StdMutex::new(None),
                closed: Mutex::new(false),
                closed_signal: tokio::sync::watch::channel(false).0,
                external_bridge: StdMutex::new(std::sync::Weak::new()),
                file_io_bridge: StdMutex::new(std::sync::Weak::new()),
            }),
        });
        let runtime = session.runtime.clone();
        let writer = tokio::spawn(async move {
            if write_commands(stdin, outbound, runtime.pending.clone())
                .await
                .is_err()
            {
                runtime.fail_closed();
            }
        });
        *session.writer_abort.lock().expect("writer abort") = Some(writer.abort_handle());
        (session.clone(), TestEvents(session))
    }

    pub fn ready(&self) -> Value {
        self.ready.clone()
    }

    /// Finalize only a fork's native-selected destination after validated get_state
    /// readback and before publication. Ordinary owners cannot be rebound.
    pub(crate) fn finalize_fork_destination(&self, actual_id: &str) -> Result<(), &'static str> {
        if !self
            .launch_options
            .as_ref()
            .is_some_and(|options| options.fork_source.is_some())
        {
            return Err("native owner is not a fork");
        }
        let bound = self.fork_destination.get_or_init(|| actual_id.to_owned());
        if bound == actual_id {
            Ok(())
        } else {
            Err("native fork destination identity differs")
        }
    }

    /// Identity owned by this native session. Ready does not advertise sessionId;
    /// ordinary launch metadata stays unchanged, while forks fail closed until
    /// the service finalizes their native-selected destination exactly once.
    pub(crate) fn bound_session_id(&self) -> Option<&str> {
        if let Some(options) = &self.launch_options {
            return if options.fork_source.is_some() {
                self.fork_destination.get().map(String::as_str)
            } else {
                Some(&options.session_id)
            };
        }
        // In-memory peers have no native launch options. This fixture-only field
        // supplies the same binding without changing production ready parsing.
        #[cfg(any(test, feature = "test-support"))]
        {
            self.ready["sessionId"].as_str()
        }
        #[cfg(not(any(test, feature = "test-support")))]
        {
            None
        }
    }

    /// Whether the native ready frame advertises an optional RPC command.
    /// Durable support requires an explicit capability advertisement so an old
    /// host cannot be crashed by an unknown optional command.
    pub fn supports_command(&self, command: &str) -> bool {
        self.ready
            .get("supportedCommands")
            .and_then(Value::as_array)
            .is_some_and(|commands| commands.iter().any(|value| value.as_str() == Some(command)))
    }

    /// Whether the native ready frame advertises an optional event stream.
    pub fn supports_event(&self, event: &str) -> bool {
        self.ready
            .get("supportedEvents")
            .and_then(Value::as_array)
            .is_some_and(|events| events.iter().any(|value| value.as_str() == Some(event)))
    }
    /// Identifies the native host lifetime to which projected cursors belong.
    pub fn event_epoch(&self) -> uuid::Uuid {
        self.event_epoch
    }

    pub(crate) async fn replay_head(&self) -> (u64, bool) {
        let history = self.runtime.history.lock().await;
        (history.latest(), history.is_terminal())
    }

    pub fn subscribe(&self) -> broadcast::Receiver<BufferedEvent> {
        self.runtime.events.subscribe()
    }

    /// Capture an event boundary after subscribing. Check that the sequence
    /// and retained history agree while publication is excluded.
    pub async fn history_boundary(&self) -> Result<u64, String> {
        let history = self.runtime.history.lock().await;
        let latest = self.runtime.seq.load(Ordering::SeqCst);
        if history.latest() != latest {
            return Err("history event publication in flight; retry load".into());
        }
        Ok(latest)
    }

    pub(crate) fn history_cancellation(&self) -> tokio::sync::watch::Receiver<u64> {
        self.cancellation.subscribe()
    }

    /// Retained projected events in sequence order.
    pub async fn history(&self, after: Option<u64>) -> Vec<BufferedEvent> {
        self.buffered_replay(after).await.2
    }

    /// Capture replay and its boundaries under one history guard. Clone only
    /// the events that the caller can use.
    pub(crate) async fn buffered_replay(
        &self,
        after: Option<u64>,
    ) -> (u64, bool, Vec<BufferedEvent>) {
        let (latest, gap, replay, _) = self.buffered_subscription(after).await;
        (latest, gap, replay)
    }

    pub(crate) async fn buffered_subscription(
        &self,
        after: Option<u64>,
    ) -> (u64, bool, Vec<BufferedEvent>, bool) {
        let history = self.runtime.history.lock().await;
        let latest = history.latest();
        let gap = history.has_gap(after);
        let replay = history.after(after.unwrap_or_default()).cloned().collect();
        (latest, gap, replay, history.is_terminal())
    }

    /// Select bounded metadata without first cloning arbitrary message/tool bodies.
    /// The end boundary and retained events are sampled under the same lock.
    /// In-flight/future publication remains beyond this boundary for live replay.
    pub(crate) async fn map_history<T, E>(
        &self,
        after: u64,
        mut project: impl FnMut(&BufferedEvent) -> Result<Option<T>, E>,
    ) -> Result<(u64, Vec<T>), ReplayError<E>> {
        let history = self.runtime.history.lock().await;
        let last = history.latest();
        if history.has_gap(Some(after)) {
            return Err(ReplayError::Gap);
        }
        let mut cursor = after;
        let mut selected = Vec::new();
        for event in history.after(after) {
            if cursor.checked_add(1) != Some(event.seq) {
                return Err(ReplayError::Gap);
            }
            if let Some(value) = project(event).map_err(ReplayError::Projection)? {
                selected.push(value);
            }
            cursor = event.seq;
        }
        Ok((last, selected))
    }

    /// The first prompt becomes the sidebar title. Returns whether it was set.
    pub async fn set_title_if_empty(&self, title: &str) -> bool {
        let mut state = self.runtime.state.write().await;
        if state.title.is_some() {
            return false;
        }
        state.title = Some(title.to_string());
        state.updated_at = now_ms();
        true
    }

    pub(crate) fn is_shared_area(&self) -> bool {
        self.ready["sharedHostArea"].is_string()
    }

    pub(crate) fn area_session_dir(&self) -> Option<PathBuf> {
        self.launch_options
            .as_ref()
            .filter(|_| self.is_shared_area())?
            .session_dir
            .clone()
    }

    /// Best-effort `stop` before the registry drops this session.
    pub async fn stop(&self) {
        if self.is_shared_area() || self.socket_eof.is_some() {
            self.runtime.closed_signal.send_replace(true);
            return;
        }
        if let Some(service) = self.runtime.file_io() {
            service.close();
        }
        if let Some(bridge) = self.runtime.bridge() {
            bridge.close();
        }
        let _ = self
            .commands
            .send(Outbound {
                value: json!({"type": "stop", "id": uuid::Uuid::new_v4().to_string()}),
                pending_id: None,
                control: None,
            })
            .await;
    }

    pub async fn shutdown(&self) {
        if self.socket_eof.is_some() {
            let _ = self.await_resource_exit().await;
            return;
        }
        let _guard = self.shutdown_gate.lock().await;
        let _ = tokio::time::timeout(Duration::from_secs(1), self.stop()).await;
        let mut worker = self.worker.lock().await;
        if let Some(task) = worker.as_mut() {
            if tokio::time::timeout(Duration::from_secs(3), &mut *task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
        worker.take();
        drop(worker);
        self.terminate_worker().await;
        if let Some(child) = &self.child_owner {
            let _ = child.stop_checked().await;
        }
    }

    /// Retire only a provably idle native session. Admission and the run lease
    /// are acquired without waiting, then held through child exit/reaping.
    /// Callers that must survive request cancellation should retain their task;
    /// this method does not create a second request-lifetime wrapper.
    pub async fn shutdown_if_idle(&self) -> Result<(), IdleCloseError> {
        self.shutdown_if_idle_when(std::future::ready(Some(())))
            .await
            .map(|_| ())
    }

    /// After native probing, obtain the caller's guard for committing an idle
    /// close. A refused guard leaves a live host open and returns false.
    pub(crate) async fn shutdown_if_idle_when<G>(
        &self,
        close_guard: impl std::future::Future<Output = Option<G>>,
    ) -> Result<bool, IdleCloseError> {
        if *self.runtime.closed_signal.borrow() {
            return self.shutdown_idle_child().await.map(|()| true);
        }
        let _admission = self
            .admission_gate
            .clone()
            .try_write_owned()
            .map_err(|_| IdleCloseError::Busy)?;
        // Closure can race acquisition. Closed sessions need no idle proof.
        if *self.runtime.closed_signal.borrow() {
            return self.shutdown_idle_child().await.map(|()| true);
        }
        let _run = self.try_run_lease().map_err(|_| IdleCloseError::Busy)?;
        drop(self.idle_projection().await?);

        // Do not call send(): we already own exclusive admission. The closed
        // signal still cancels these bounded, directly dispatched probes.
        let state = self.idle_close_probe("get_state", json!({})).await?;
        match state.get("activeOperation") {
            Some(Value::Null) => {}
            Some(_) => return Err(IdleCloseError::Busy),
            None => {
                return Err(IdleCloseError::Unavailable(
                    "get_state omitted activeOperation".into(),
                ));
            }
        }
        for name in ["steering", "followUp"] {
            let queue = state
                .get("queue")
                .and_then(|queue| queue.get(name))
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    IdleCloseError::Unavailable(format!("get_state omitted queue.{name} array"))
                })?;
            if !queue.is_empty() {
                return Err(IdleCloseError::Busy);
            }
        }
        if self.supports_command("get_history") {
            // Only the separately reported openOperations are needed here.
            let history = self
                .idle_close_probe("get_history", json!({"limit":1}))
                .await?;
            let operations = history["openOperations"].as_array().ok_or_else(|| {
                IdleCloseError::Unavailable("get_history omitted openOperations array".into())
            })?;
            if !operations.is_empty() {
                return Err(IdleCloseError::Busy);
            }
        }
        let Some(close_guard) = close_guard.await else {
            return Ok(false);
        };
        // Keep the projection and activity stable through the close decision.
        {
            let state = self.idle_projection().await?;
            // Existing senders waiting for admission now see a closed host.
            self.runtime.closed_signal.send_replace(true);
            drop(state);
        }
        drop(close_guard);
        self.shutdown_idle_child().await.map(|()| true)
    }

    /// Cancel projected dialogs that nobody has answered for longer than the
    /// idle budget. This is the graceful counterpart to `shutdown_if_idle`:
    /// a pending `ask_user` (or permission gate) keeps the native run lease and
    /// the host process alive, and `idle_projection` deliberately
    /// refuses to retire such a session. Sending the ordinary cancellation
    /// lets the plugin's `poll` observe `cancelled`, settle the tool call and
    /// return the run to `ready`, after which the normal idle reaper can close
    /// the host without interrupting an active operation.
    ///
    /// Returns the number of dialogs cancelled. Only `awaiting_input` sessions
    /// with projected dialogs are touched; `running` sessions are never
    /// interrupted.
    pub async fn cancel_stale_dialogs(&self) -> Result<usize, String> {
        self.cancel_stale_dialogs_when(|| std::future::ready(Some(())))
            .await
    }

    /// Check the caller's idle guard for each cancellation when it is ready
    /// to enter the writer queue.
    pub(crate) async fn cancel_stale_dialogs_when<G, F>(
        &self,
        still_stale: impl Fn() -> F,
    ) -> Result<usize, String>
    where
        F: std::future::Future<Output = Option<G>>,
    {
        let snapshot = self.snapshot().await;
        if snapshot.status != "awaiting_input" || snapshot.pending_dialogs.is_empty() {
            return Ok(0);
        }
        let mut cancelled = 0;
        for dialog in &snapshot.pending_dialogs {
            let Some(request_id) = dialog.get("requestId").and_then(Value::as_str) else {
                continue;
            };
            if request_id.trim().is_empty() {
                continue;
            }
            let _admission = self.admission_gate.read().await;
            let admission = async {
                let activity = still_stale().await?;
                let state = self.runtime.state.read().await;
                let pending = state.status == "awaiting_input"
                    && state
                        .pending_dialogs
                        .iter()
                        .any(|dialog| dialog["requestId"].as_str() == Some(request_id));
                pending.then_some((activity, state))
            };
            let Some(response) = self
                .send_unadmitted_when(
                    json!({"type":"ui_dialog_response","requestId":request_id,"cancelled":true}),
                    Duration::from_secs(15),
                    admission,
                )
                .await?
            else {
                continue;
            };
            if response["success"] != true {
                return Err(format!(
                    "ui_dialog_response: {}",
                    response["error"].as_str().unwrap_or("invalid RPC response")
                ));
            }
            cancelled += 1;
        }
        Ok(cancelled)
    }

    async fn idle_projection(
        &self,
    ) -> Result<tokio::sync::RwLockReadGuard<'_, HostState>, IdleCloseError> {
        let state = self.runtime.state.read().await;
        if !state.pending_dialogs.is_empty()
            || matches!(state.status.as_str(), "running" | "awaiting_input")
            || self
                .runtime
                .execution
                .lock()
                .expect("execution admission")
                .unsettled()
        {
            return Err(IdleCloseError::Busy);
        }
        if state.status != "ready" {
            return Err(IdleCloseError::Unavailable(format!(
                "session status is {}",
                state.status
            )));
        }
        Ok(state)
    }

    async fn idle_close_probe(
        &self,
        command: &str,
        mut request: Value,
    ) -> Result<Value, IdleCloseError> {
        request["type"] = json!(command);
        let mut reply = self
            .send_unadmitted(request, Duration::from_secs(15))
            .await
            .map_err(IdleCloseError::Unavailable)?;
        if reply["success"] != true || !reply["data"].is_object() {
            return Err(IdleCloseError::Unavailable(format!(
                "{command} returned unsuccessful or invalid state"
            )));
        }
        Ok(reply["data"].take())
    }

    async fn shutdown_idle_child(&self) -> Result<(), IdleCloseError> {
        if self.socket_eof.is_some() {
            return self
                .await_resource_exit()
                .await
                .map_err(|error| IdleCloseError::Unavailable(error.to_string()));
        }
        self.shutdown().await;
        // shutdown's legacy best-effort contract is unchanged. This stricter
        // API may only report success once the independent reaper confirms exit.
        if let Some(child) = &self.child_owner {
            child
                .stop_checked()
                .await
                .map_err(IdleCloseError::Unavailable)?;
        }
        Ok(())
    }

    pub(crate) fn observe_turn_ends(&self) -> tokio::sync::watch::Receiver<TurnEndObservation> {
        self.runtime.turn_end_observer.clone()
    }

    pub(crate) async fn list_snapshot(&self) -> HostListSnapshot {
        let state = self.runtime.state.read().await;
        let last_turn_ended_at = state.turn_end.borrow().ended_at;
        HostListSnapshot {
            status: state.status.clone(),
            last_error: state.last_error.clone(),
            latest_settlement: state.latest_settlement.clone(),
            last_turn_ended_at,
            title: state.title.clone(),
            updated_at: state.updated_at,
            last_seq: state.last_seq,
        }
    }

    pub async fn snapshot(&self) -> HostSnapshot {
        let state = self.runtime.state.read().await;
        let last_turn_ended_at = state.turn_end.borrow().ended_at;
        HostSnapshot {
            ready: self.ready(),
            status: state.status.clone(),
            last_error: state.last_error.clone(),
            latest_settlement: state.latest_settlement.clone(),
            last_turn_ended_at,
            pending_dialog: state.pending_dialogs.first().cloned(),
            pending_dialogs: state.pending_dialogs.clone(),
            title: state.title.clone(),
            created_at: state.created_at,
            updated_at: state.updated_at,
            last_seq: state.last_seq,
        }
    }

    /// Read authoritative session state while no prompt lease is held.
    pub async fn state(&self) -> Result<Value, String> {
        let _prompt = self.try_run_lease()?;
        let response = self
            .send_timeout(
                json!({"type":"get_state"}),
                std::time::Duration::from_secs(15),
            )
            .await?;
        if response["success"] != true {
            return Err(format!(
                "open session: {}",
                response["error"].as_str().unwrap_or("invalid RPC response")
            ));
        }
        if !response["data"].is_object() {
            return Err("open session: invalid RPC state data".into());
        }
        Ok(response["data"].clone())
    }

    async fn runtime_command(&self, kind: &str, params: Value) -> Result<Value, String> {
        self.command(kind, params, Duration::from_secs(15)).await
    }
    /// The model catalog the child can switch to (`get_available_models`).
    pub async fn available_models(&self) -> Result<Value, String> {
        Ok(self
            .runtime_command("get_available_models", json!({}))
            .await?["models"]
            .clone())
    }

    /// Read the child's state without acquiring the prompt lock. Used by
    /// `session/set_config_option`, which must also work while a prompt runs
    /// (the locked [`Self::state`] would reject it).
    pub async fn state_unlocked(&self) -> Result<Value, String> {
        self.runtime_command("get_state", json!({})).await
    }

    /// Switch the child's active model (`set_model`).
    pub async fn set_model(&self, model_id: &str, provider: Option<&str>) -> Result<(), String> {
        let mut params = serde_json::Map::new();
        params.insert("modelId".to_string(), json!(model_id));
        // Keep the legacy field for older rpi RPC hosts; current hosts ignore it.
        params.insert("model".to_string(), json!(model_id));
        if let Some(provider) = provider {
            params.insert("provider".to_string(), json!(provider));
        }
        self.runtime_command("set_model", Value::Object(params))
            .await?;
        Ok(())
    }

    /// The thinking levels the current model supports (`get_available_thinking_levels`).
    pub async fn available_thinking_levels(&self) -> Result<Value, String> {
        Ok(self
            .runtime_command("get_available_thinking_levels", json!({}))
            .await?["levels"]
            .clone())
    }

    /// Switch the child's thinking level (`set_thinking_level`).
    pub async fn set_thinking_level(&self, level: &str) -> Result<(), String> {
        let mut params = serde_json::Map::new();
        params.insert("level".to_string(), json!(level));
        self.runtime_command("set_thinking_level", Value::Object(params))
            .await?;
        Ok(())
    }

    /// Append a protocol-neutral custom entry to the native session branch.
    pub async fn append_custom_entry(
        &self,
        custom_type: &str,
        data: Value,
    ) -> Result<Value, String> {
        if custom_type.trim().is_empty() {
            return Err("append_entry: custom type is required".into());
        }
        self.runtime_command(
            "append_entry",
            json!({"customType": custom_type, "data": data}),
        )
        .await
    }

    pub async fn send(&self, value: Value) -> Result<Value, String> {
        self.send_timeout(value, Duration::from_secs(300)).await
    }

    pub async fn send_timeout(&self, value: Value, timeout: Duration) -> Result<Value, String> {
        let _admission = self.admission_gate.read().await;
        self.send_unadmitted(value, timeout).await
    }

    async fn send_unadmitted(&self, value: Value, timeout: Duration) -> Result<Value, String> {
        self.send_unadmitted_when(value, timeout, std::future::ready(Some(())))
            .await?
            .ok_or_else(|| "native rpi command admission was declined".into())
    }

    async fn send_unadmitted_when<G>(
        &self,
        value: Value,
        timeout: Duration,
        admission: impl std::future::Future<Output = Option<G>>,
    ) -> Result<Option<Value>, String> {
        let mut closed = self.runtime.closed_signal.subscribe();
        self.ensure_running().await?;
        tokio::select! {
            biased;
            _ = closed.wait_for(|closed| *closed) => Err("native rpi host closed".into()),
            response = dispatch_when(&self.commands, &self.runtime.pending, value, timeout, None, Some(self.runtime.execution.clone()), admission) => response,
        }
    }

    pub async fn execute_extension_command(
        &self,
        command: &str,
        args: Value,
    ) -> Result<Value, String> {
        self.command(
            "execute_command",
            json!({
                "command": command,
                "args": args.to_string(),
            }),
            Duration::from_secs(30),
        )
        .await
    }

    pub async fn command(
        &self,
        kind: &str,
        mut params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let object = params
            .as_object_mut()
            .ok_or_else(|| format!("{kind}: params must be an object"))?;
        object.insert("type".into(), json!(kind));
        let response = self.send_timeout(params, timeout).await?;
        if response["success"] != true {
            return Err(format!(
                "{kind}: {}",
                response["error"].as_str().unwrap_or("invalid RPC response")
            ));
        }
        Ok(response["data"].clone())
    }
}

impl Drop for HostSession {
    fn drop(&mut self) {
        self.runtime.closed_signal.send_replace(true);
        if let Some(owner) = self.file_io_owner.lock().expect("file I/O owner").take() {
            owner.close();
        }
        if let Some(bridge) = self.external_owner.lock().expect("external owner").take() {
            bridge.close();
        }
        if self.socket_eof.is_some() {
            // The detached reader owns the launch guard until native EOF.
            return;
        }
        if let Ok(worker) = self.worker.try_lock() {
            if let Some(task) = worker.as_ref() {
                task.abort();
            }
        }
        if let Some(writer) = self.writer_abort.lock().expect("writer abort").take() {
            writer.abort();
        }
        self.runtime.finish_timings();
        self.runtime.fail_pending();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(self.runtime.clone().terminate(self.worker.clone()));
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl HostSession {
    /// Test-only handle for publishing native frames without a transport.
    pub fn test_events(self: &Arc<Self>) -> TestEvents {
        TestEvents(self.clone())
    }
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Clone)]
pub struct TestEvents(Arc<HostSession>);
#[cfg(any(test, feature = "test-support"))]
impl TestEvents {
    /// Fixture equivalent of a non-response frame passing through native projection.
    pub async fn send_projected(&self, value: Value) {
        assert_ne!(value["type"], "response");
        let (_, execution) = self.send_observed(value.clone());
        publish_with_execution(
            &self.0.runtime.events,
            &self.0.runtime.history,
            &self.0.runtime.state,
            &self.0.runtime.seq,
            value,
            execution,
        )
        .await;
    }

    pub fn send(&self, value: Value) -> Result<usize, broadcast::error::SendError<Value>> {
        self.send_observed(value).0
    }

    fn send_observed(
        &self,
        value: Value,
    ) -> (
        Result<usize, broadcast::error::SendError<Value>>,
        Option<ExecutionProjection>,
    ) {
        if self.0.runtime.route_external(&value).is_err()
            || self.0.runtime.route_file_io(&value).is_err()
        {
            self.0.runtime.fail_closed();
            return (Err(broadcast::error::SendError(value)), None);
        }
        let execution = self
            .0
            .runtime
            .execution
            .lock()
            .expect("execution admission")
            .observe(&value);
        let mut delivered = false;
        if value["type"] == "response" {
            if let Some(key) = value["id"].as_str() {
                if let Some(reply) = self.0.runtime.pending.lock().expect("pending").remove(key) {
                    delivered = reply.send(Ok(value.clone())).is_ok();
                }
            }
        }
        let result = match self.0.runtime.raw_events.send(value) {
            Err(_) if delivered => Ok(0),
            result => result,
        };
        (result, execution)
    }
}

/// Tag an event with its session sequence, remember it for replay, update the
/// derived status, then fan it out to live subscribers.
async fn publish(
    events: &broadcast::Sender<BufferedEvent>,
    history: &Arc<Mutex<ReplayHistory>>,
    state: &Arc<RwLock<HostState>>,
    seq: &AtomicU64,
    value: Value,
) {
    publish_with_execution(events, history, state, seq, value, None).await;
}

async fn publish_with_execution(
    events: &broadcast::Sender<BufferedEvent>,
    history: &Arc<Mutex<ReplayHistory>>,
    state: &Arc<RwLock<HostState>>,
    seq: &AtomicU64,
    mut value: Value,
    execution: Option<ExecutionProjection>,
) {
    // Acquire both guards before changing the cursor or projection. A reader
    // cancelled while waiting cannot leave a hole, and finalization cannot
    // overtake an event that has already updated the projection.
    let mut history = history.lock().await;
    let mut state = state.write().await;
    let next = seq.fetch_add(1, Ordering::SeqCst) + 1;
    let mut turn_end = None;
    {
        state.live_message.project(&mut value);
        let kind = value["type"].as_str().unwrap_or("message");
        state.last_seq = next;
        state.updated_at = now_ms();
        match kind {
            "agent_start" | "operation_accepted" if execution.is_none() => {
                state.status = "running".into();
                state.resource_unsettled = true;
            }
            "ui_dialog_request" => {
                state.status = "awaiting_input".into();
                if let Some(current) = state
                    .pending_dialogs
                    .iter_mut()
                    .find(|dialog| dialog.get("requestId") == value.get("requestId"))
                {
                    *current = value.clone();
                } else {
                    state.pending_dialogs.push(value.clone());
                }
            }
            "ui_dialog_closed" => {
                state
                    .pending_dialogs
                    .retain(|dialog| dialog.get("requestId") != value.get("requestId"));
                if state.pending_dialogs.is_empty() && state.status == "awaiting_input" {
                    state.status = "running".into();
                }
            }
            "agent_settled" if execution.map_or(true, |p| p.settlement) => {
                if execution.map_or(true, |p| !p.busy) {
                    state.status = "ready".into();
                    state.resource_unsettled = false;
                    // Correlated hosts close dialogs explicitly. A command's
                    // completion must not cancel an unrelated plugin question.
                    if execution.is_none() {
                        state.pending_dialogs.clear();
                    }
                }
                state.latest_settlement = Some(value.clone());
                state.last_error = value
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let ended_at = value
                    .get("timestamp")
                    .and_then(Value::as_u64)
                    .unwrap_or_else(now_ms);
                let current = *state.turn_end.borrow();
                if current.ended_at.is_none_or(|previous| ended_at > previous) {
                    turn_end = Some(TurnEndObservation {
                        ended_at: Some(ended_at),
                        ..current
                    });
                }
            }
            "host_closed" => {
                state.status = "closed".into();
                state.pending_dialogs.clear();
                turn_end = Some(TurnEndObservation {
                    closed: true,
                    ..*state.turn_end.borrow()
                });
            }
            "host_error" => {
                state.last_error = value
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            }
            _ => {}
        }
        if let Some(execution) = execution.filter(|_| kind != "host_closed") {
            state.resource_unsettled = execution.busy;
            state.status = if !state.pending_dialogs.is_empty() {
                "awaiting_input"
            } else if execution.busy {
                "running"
            } else {
                "ready"
            }
            .into();
        }
    }
    let buffered = BufferedEvent { seq: next, value };
    history.push(&buffered);
    let _ = events.send(buffered);
    if let Some(observation) = turn_end {
        state.turn_end.send_replace(observation);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    include!("host_compact_tests.rs");
    include!("external_tools_host_tests.rs");
    include!("host_file_io_tests.rs");
    include!("host_retirement_tests.rs");
    include!("host_execution_tests.rs");

    #[tokio::test]
    async fn child_binding_identity_uses_launch_metadata_not_a_ready_wire_field() {
        let (writer, _peer) = tokio::io::duplex(1024);
        let (mut session, injector) =
            HostSession::test_connection_with_ready(writer, 16, json!({"type":"ready"}));
        drop(injector);
        let host = Arc::get_mut(&mut session).expect("only the native owner retains its binding");
        host.launch_options = Some(SessionOptions {
            executable: PathBuf::from("must-not-launch"),
            project: PathBuf::from("unused"),
            session_id: "bound-session".into(),
            session_dir: None,
            saved_session: None,
            fork_source: None,
            timings_dir: PathBuf::from("unused"),
            model: None,
            provider: None,
            permission_gate: false,
            bypass: false,
            resources: None,
        });
        assert_eq!(host.bound_session_id(), Some("bound-session"));
        assert!(host.finalize_fork_destination("bound-session").is_err());
        assert!(host.finalize_fork_destination("different-session").is_err());
        host.ready["sessionId"] = json!("unrelated-ready-extension");
        assert_eq!(host.bound_session_id(), Some("bound-session"));
        session.shutdown().await;
    }

    #[tokio::test]
    async fn fork_destination_binding_is_finalized_once_and_used_by_child_identity_checks() {
        use crate::service::{
            child_summaries, tool_program_queries::ChildPageQuery, BackendConfig, Service,
        };
        let mut ready_bytes = &b"{\"type\":\"ready\",\"protocol\":\"rpi\"}\n"[..];
        let mut ready = read_ready(&mut ready_bytes, Duration::from_secs(1))
            .await
            .unwrap();
        assert!(ready.get("sessionId").is_none());
        ready["supportedCommands"] = json!([
            "get_tool_program_children",
            "get_tool_program_child_phases",
            "get_tool_program_child_body"
        ]);
        ready["toolProgramChildren"] = json!({
            "version":1,"summaryCommand":"get_tool_program_children",
            "phaseCommand":"get_tool_program_child_phases","bodyCommand":"get_tool_program_child_body",
            "maxCount":32,"maxPhaseCandidates":128,"maxResponseBytes":131072,
            "responseBytesScope":"pageBytes","maxBodyDecodedBytes":65536,
            "summaryState":"unknown","recovery":"readOnly"
        });
        let (writer, peer) = tokio::io::duplex(4096);
        let (mut session, injector) = HostSession::test_connection_with_ready(writer, 16, ready);
        drop(injector);
        let host = Arc::get_mut(&mut session).unwrap();
        host.launch_options = Some(SessionOptions {
            executable: PathBuf::from("must-not-launch"),
            project: PathBuf::from("unused"),
            session_id: "requested-destination".into(),
            session_dir: None,
            saved_session: None,
            fork_source: Some("source-session".into()),
            timings_dir: PathBuf::from("unused"),
            model: None,
            provider: None,
            permission_gate: false,
            bypass: false,
            resources: None,
        });
        assert_eq!(host.bound_session_id(), None);
        let root = std::env::temp_dir().join(format!("rpi-fork-binding-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let service = Service::new(BackendConfig {
            project: root.clone(),
            registry: root.join("registry.json"),
            rpi_bin: root.join("must-not-launch"),
            ..Default::default()
        })
        .unwrap();
        for id in ["actual-destination", "requested-destination"] {
            service.test_register_host(id, session.clone()).await;
        }
        let query = || {
            serde_json::from_value::<ChildPageQuery>(json!({
                "leafId":null,"cursor":null,"direction":"newestFirst","limit":1,"maxBytes":32768
            }))
            .unwrap()
        };
        assert_eq!(
            child_summaries(&service, "actual-destination".into(), query())
                .await
                .unwrap_err()
                .0,
            crate::reply::ReplyKind::HostUnavailable
        );
        session
            .finalize_fork_destination("actual-destination")
            .unwrap();
        assert_eq!(session.bound_session_id(), Some("actual-destination"));
        assert!(session
            .finalize_fork_destination("actual-destination")
            .is_ok());
        assert!(session
            .finalize_fork_destination("requested-destination")
            .is_err());
        assert_eq!(session.bound_session_id(), Some("actual-destination"));
        assert_eq!(
            child_summaries(&service, "requested-destination".into(), query())
                .await
                .unwrap_err()
                .0,
            crate::reply::ReplyKind::HostUnavailable
        );
        let mut peer = BufReader::new(peer);
        let mut line = String::new();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), peer.read_line(&mut line))
                .await
                .is_err(),
            "unfinalized/requested identity checks must not issue an RPC"
        );
        let replies = TestEvents(session.clone());
        let responder = tokio::spawn(async move {
            peer.read_line(&mut line).await.unwrap();
            let command: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(command["type"], "get_tool_program_children");
            replies
                .send(json!({"type":"response","id":command["id"],"success":true,
                "data":{"leafId":"leaf","children":[],"nextCursor":null,"scanExhausted":true}}))
                .unwrap();
        });
        assert!(
            child_summaries(&service, "actual-destination".into(), query())
                .await
                .is_ok()
        );
        responder.await.unwrap();
        session.shutdown().await;
        drop(service);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn cancelled_publication_does_not_advance_the_replay_cursor() {
        let (stdin, _peer) = tokio::io::duplex(4096);
        let (session, events) = HostSession::test_connection(stdin, 16);
        let mut receiver = session.subscribe();
        let history = session.runtime.history.lock().await;
        {
            let publication = events.send_projected(json!({"type":"host_error"}));
            tokio::pin!(publication);
            assert!(futures_util::poll!(&mut publication).is_pending());
        }
        drop(history);
        assert_eq!(session.snapshot().await.last_seq, 0);
        assert_eq!(session.history_boundary().await.unwrap(), 0);
        events.send_projected(json!({"type":"host_closed"})).await;
        assert_eq!(receiver.recv().await.unwrap().seq, 1);
        assert_eq!(session.history(None).await[0].seq, 1);
    }

    #[tokio::test]
    async fn bounded_history_boundary_fails_on_publication_and_changes() {
        let (stdin, _peer) = tokio::io::duplex(4096);
        let (session, _injector) = HostSession::test_connection(stdin, 16);
        let read = crate::history::page::HistoryRead::begin(session.clone())
            .await
            .unwrap();
        assert_eq!(session.history_boundary().await.unwrap(), 0);
        publish(
            &session.runtime.events,
            &session.runtime.history,
            &session.runtime.state,
            &session.runtime.seq,
            json!({"type":"session_entry_committed"}),
        )
        .await;
        assert_eq!(session.history_boundary().await.unwrap(), 1);
        // Fallback cannot turn a changed event boundary into a successful empty read.
        assert!(read.ensure_active().is_ok());
        session.runtime.seq.fetch_add(1, Ordering::SeqCst);
        assert!(session
            .history_boundary()
            .await
            .unwrap_err()
            .contains("in flight"));
        drop(read);
        assert!(session.try_run_lease().is_ok());
    }

    #[tokio::test]
    async fn compact_live_projection_is_replayable_without_changing_raw_frames() {
        let (writer, _peer) = tokio::io::duplex(4096);
        let (session, _injector) = HostSession::test_connection(writer, 32);
        let mut raw_receiver = session.subscribe_raw();
        let mut projected_receiver = session.subscribe();
        let frames: Vec<Value> =
            serde_json::from_str(include_str!("../tests/fixtures/compact-deltas.json")).unwrap();
        let mut tracker = crate::run::RunTracker::new(json!("prompt"));
        tracker.observe(
            &json!({"type":"response","id":"prompt","success":true,"data":{"accepted":true}}),
            false,
        );
        for (index, raw) in frames.iter().enumerate() {
            // Same ordering as the native reader: raw first, projection second.
            session.runtime.raw_events.send(raw.clone()).unwrap();
            publish(
                &session.runtime.events,
                &session.runtime.history,
                &session.runtime.state,
                &session.runtime.seq,
                raw.clone(),
            )
            .await;
            assert_eq!(raw_receiver.recv().await.unwrap(), *raw);
            let projected = projected_receiver.recv().await.unwrap();
            assert_eq!(projected.seq, index as u64 + 1);
            let replay = session.history(Some(index as u64)).await;
            assert_eq!(replay.len(), 1);
            assert_eq!(replay[0].value, projected.value);
            if raw["eventType"] == "text_delta" || raw["eventType"] == "thinking_delta" {
                assert!(raw.get("message").is_none());
                assert_eq!(projected.value["message"]["role"], "assistant");
            }
            let progress = tracker.observe(raw, false);
            if raw["type"] == "agent_settled" {
                assert_eq!(
                    progress.outcome,
                    Some(Ok(crate::run::RunOutcome::Completed))
                );
            } else {
                assert!(progress.outcome.is_none(), "message_end is not settlement");
            }
        }
        assert_eq!(session.snapshot().await.status, "ready");
        assert_eq!(session.snapshot().await.last_seq, frames.len() as u64);
        session.shutdown().await;
    }

    #[tokio::test]
    async fn forced_close_and_shutdown_timeout_finalize_all_session_observers_once() {
        for graceful in [false, true] {
            let root = std::env::temp_dir().join(format!("rpi-close-{}", uuid::Uuid::new_v4()));
            let path = root.join("timings.json");
            let (stdin, peer) = tokio::io::duplex(4096);
            let (session, injector) = HostSession::test_connection(stdin, 16);
            drop(injector);
            // Simulate a host that ignores stop and keeps stdout open.
            let worker = tokio::spawn(std::future::pending());
            let worker_abort = worker.abort_handle();
            *session.worker.lock().await = Some(worker);
            let mut timings = crate::timing::ToolTimings::load(path.clone()).unwrap();
            timings.event(&mut json!({"type":"tool_execution_start","toolCallId":"interrupted"}));
            *session.runtime.timings.lock().unwrap() = Some(timings);
            publish(
                &session.runtime.events,
                &session.runtime.history,
                &session.runtime.state,
                &session.runtime.seq,
                json!({"type":"ui_dialog_request","requestId":"question"}),
            )
            .await;
            let mut raw = session.subscribe_raw();
            let mut projected = session.subscribe();
            let waiting = session.clone();
            let request =
                tokio::spawn(async move { waiting.send(json!({"type":"get_state"})).await });
            let mut reader = BufReader::new(peer);
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(1), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(session.runtime.pending.lock().unwrap().len(), 1);

            if graceful {
                session.shutdown().await;
            } else {
                session.terminate().await;
            }
            assert!(worker_abort.is_finished());
            assert!(tokio::time::timeout(Duration::from_secs(1), request)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err()
                .contains("closed"));
            assert_eq!(raw.recv().await.unwrap()["type"], "host_closed");
            let closed = projected.recv().await.unwrap();
            assert_eq!(closed.value["type"], "host_closed");
            assert_eq!(closed.seq, 2);
            let snapshot = session.snapshot().await;
            assert_eq!(snapshot.status, "closed");
            assert_eq!(snapshot.last_seq, closed.seq);
            assert!(snapshot.pending_dialogs.is_empty());
            assert!(session.runtime.pending.lock().unwrap().is_empty());
            let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert!(saved.get("interrupted").is_some());
            assert_eq!(session.history(Some(1)).await.len(), 1);
            assert!(session.send(json!({"type":"get_state"})).await.is_err());
            session.terminate().await;
            assert!(matches!(
                raw.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));
            assert!(matches!(
                projected.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ));
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[tokio::test]
    async fn dropping_the_owner_publishes_a_final_close_to_existing_subscribers() {
        let (stdin, _peer) = tokio::io::duplex(64);
        let (session, injector) = HostSession::test_connection(stdin, 16);
        drop(injector);
        let mut raw = session.subscribe_raw();
        let mut projected = session.subscribe();
        drop(session);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), raw.recv())
                .await
                .unwrap()
                .unwrap()["type"],
            "host_closed"
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), projected.recv())
                .await
                .unwrap()
                .unwrap()
                .value["type"],
            "host_closed"
        );
    }

    #[tokio::test]
    async fn cancelled_shutdown_retains_the_worker_and_termination_still_finishes() {
        let (stdin, _peer) = tokio::io::duplex(4096);
        let (session, injector) = HostSession::test_connection(stdin, 16);
        drop(injector);
        let worker = tokio::spawn(std::future::pending());
        let abort = worker.abort_handle();
        *session.worker.lock().await = Some(worker);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), session.shutdown())
                .await
                .is_err()
        );
        assert!(session.worker.lock().await.is_some());
        assert!(!abort.is_finished());

        // Delay publication by the retained finalizer, then cancel its caller.
        let history = session.runtime.history.lock().await;
        let mut projected = session.subscribe();
        let mut raw = session.subscribe_raw();
        let mut closed = session.closed_receiver();
        let closing = session.clone();
        let caller = tokio::spawn(async move { closing.terminate().await });
        tokio::time::timeout(Duration::from_secs(1), closed.wait_for(|closed| *closed))
            .await
            .unwrap()
            .unwrap();
        assert_ne!(session.snapshot().await.status, "closed");
        caller.abort();
        let _ = caller.await;
        drop(history);
        assert!(abort.is_finished());
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), projected.recv())
                .await
                .unwrap()
                .unwrap()
                .value["type"],
            "host_closed"
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), raw.recv())
                .await
                .unwrap()
                .unwrap()["type"],
            "host_closed"
        );
    }

    #[tokio::test]
    async fn termination_survives_caller_cancellation_before_joining_the_worker() {
        let (stdin, _peer) = tokio::io::duplex(64);
        let (session, injector) = HostSession::test_connection(stdin, 16);
        drop(injector);
        let worker = tokio::spawn(std::future::pending());
        let abort = worker.abort_handle();
        *session.worker.lock().await = Some(worker);
        let guard = session.worker.lock().await;
        let mut cancellation = session.cancellation.subscribe();
        let mut projected = session.subscribe();
        let closing = session.clone();
        let caller = tokio::spawn(async move { closing.terminate().await });
        tokio::time::timeout(Duration::from_secs(1), cancellation.changed())
            .await
            .unwrap()
            .unwrap();
        caller.abort();
        let _ = caller.await;
        drop(guard);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), projected.recv())
                .await
                .unwrap()
                .unwrap()
                .value["type"],
            "host_closed"
        );
        assert!(abort.is_finished());
        assert_eq!(session.snapshot().await.status, "closed");
    }

    #[tokio::test]
    async fn dialog_closure_matches_the_current_request_and_restores_running_status() {
        let (events, _) = broadcast::channel(16);
        let history = Arc::new(Mutex::new(ReplayHistory::default()));
        let state = Arc::new(RwLock::new(HostState {
            live_message: Default::default(),
            status: "ready".into(),
            last_error: None,
            latest_settlement: None,
            turn_end: tokio::sync::watch::channel(TurnEndObservation::default()).0,
            pending_dialogs: Vec::new(),
            resource_unsettled: false,
            title: None,
            created_at: 0,
            updated_at: 0,
            last_seq: 0,
        }));
        let seq = AtomicU64::new(0);
        for id in ["old", "current"] {
            publish(
                &events,
                &history,
                &state,
                &seq,
                json!({"type":"ui_dialog_request","requestId":id}),
            )
            .await;
        }
        assert_eq!(state.read().await.pending_dialogs.len(), 2);
        assert_eq!(
            state.read().await.pending_dialogs.first().unwrap()["requestId"],
            "old"
        );
        publish(
            &events,
            &history,
            &state,
            &seq,
            json!({"type":"ui_dialog_closed","requestId":"unknown"}),
        )
        .await;
        assert_eq!(state.read().await.pending_dialogs.len(), 2);
        publish(
            &events,
            &history,
            &state,
            &seq,
            json!({"type":"ui_dialog_closed","requestId":"old"}),
        )
        .await;
        assert_eq!(
            state.read().await.pending_dialogs.first().unwrap()["requestId"],
            "current"
        );
        assert_eq!(state.read().await.status, "awaiting_input");
        publish(
            &events,
            &history,
            &state,
            &seq,
            json!({"type":"ui_dialog_closed","requestId":"current"}),
        )
        .await;
        assert!(state.read().await.pending_dialogs.is_empty());
        assert_eq!(state.read().await.status, "running");
        publish(
            &events,
            &history,
            &state,
            &seq,
            json!({"type":"agent_settled","outcome":"completed"}),
        )
        .await;
        publish(
            &events,
            &history,
            &state,
            &seq,
            json!({"type":"ui_dialog_closed","requestId":"current"}),
        )
        .await;
        assert_eq!(state.read().await.status, "ready");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn broken_stdin_closes_the_host_and_fails_requests_without_waiting_for_stdout() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("rpi-broken-pipe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let script = root.join("host");
        std::fs::write(&script, "#!/bin/sh\nexec 0<&-\nprintf '{\"type\":\"ready\",\"protocol\":\"rpi\"}\\n'\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let session = HostSession::spawn(script, root.clone(), None, "test", root.join("timings"))
            .await
            .unwrap();
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            session.send(json!({"id":"test","type":"get_state"})),
        )
        .await
        .unwrap();
        assert!(response.unwrap_err().contains("closed"));
        let snapshot = session.snapshot().await;
        assert_eq!(snapshot.status, "closed");
        assert!(snapshot.last_error.unwrap().contains("failed to write"));
        let history = session.history(None).await;
        assert_eq!(
            history.iter().map(|event| event.seq).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(history[0].value["type"], "host_error");
        assert_eq!(history[1].value["type"], "host_closed");
        assert!(session.runtime.pending.lock().unwrap().is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn caller_ids_are_isolated_and_restored_even_for_null_and_missing_ids() {
        let (commands, mut outbound) = mpsc::channel::<Outbound>(8);
        let pending: Pending = Arc::new(StdMutex::new(HashMap::new()));
        let mut requests = Vec::new();
        for value in [
            json!({"id": "same", "type": "a"}),
            json!({"id": "same", "type": "b"}),
            json!({"id": null, "type": "c"}),
            json!({"type": "d"}),
        ] {
            let commands = commands.clone();
            let pending = pending.clone();
            requests.push(tokio::spawn(async move {
                dispatch(&commands, &pending, value, Duration::from_secs(1))
                    .await
                    .unwrap()
            }));
        }
        let mut frames = Vec::new();
        for _ in 0..4 {
            frames.push(outbound.recv().await.unwrap().value);
        }
        assert_eq!(pending.lock().unwrap().len(), 4);
        // Replies arrive in reverse order and must still reach their own caller.
        for frame in frames.into_iter().rev() {
            let reply = pending
                .lock()
                .unwrap()
                .remove(frame["id"].as_str().unwrap())
                .unwrap();
            reply
                .send(Ok(json!({"id": frame["id"], "command": frame["type"]})))
                .unwrap();
        }
        for (index, request) in requests.into_iter().enumerate() {
            let response = request.await.unwrap();
            assert_eq!(response["command"], ["a", "b", "c", "d"][index]);
            match index {
                0 | 1 => assert_eq!(response["id"], "same"),
                2 => assert_eq!(response.get("id"), Some(&Value::Null)),
                _ => assert!(response.get("id").is_none()),
            }
        }
        assert!(pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn queue_admission_checks_after_capacity_and_releases_a_declined_request() {
        let (commands, mut outbound) = mpsc::channel(1);
        let pending: Pending = Arc::new(StdMutex::new(HashMap::new()));
        commands
            .send(Outbound {
                value: json!({"type":"get_state"}),
                pending_id: None,
                control: None,
            })
            .await
            .unwrap();
        let still_idle = std::cell::Cell::new(true);
        let request = dispatch_when(
            &commands,
            &pending,
            json!({"type":"ui_dialog_response","cancelled":true}),
            Duration::from_secs(1),
            None,
            None,
            async { still_idle.get().then_some(()) },
        );
        tokio::pin!(request);
        assert!(futures_util::poll!(&mut request).is_pending());
        still_idle.set(false);
        outbound.recv().await.unwrap();

        assert_eq!(request.await.unwrap(), None);
        assert_eq!(commands.capacity(), 1);
        assert!(pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn queue_and_response_timeouts_and_cancellation_remove_pending_requests() {
        let (commands, mut outbound) = mpsc::channel::<Outbound>(1);
        let pending: Pending = Arc::new(StdMutex::new(HashMap::new()));
        commands
            .send(Outbound {
                value: json!({"type":"stop"}),
                pending_id: None,
                control: None,
            })
            .await
            .unwrap();
        let error = dispatch(
            &commands,
            &pending,
            json!({"type":"get_state"}),
            Duration::from_millis(20),
        )
        .await
        .unwrap_err();
        assert!(error.contains("timed out"));
        assert!(pending.lock().unwrap().is_empty());
        outbound.recv().await.unwrap();
        let error = dispatch(
            &commands,
            &pending,
            json!({"type":"get_state"}),
            Duration::from_millis(20),
        )
        .await
        .unwrap_err();
        assert!(error.contains("timed out"));
        assert!(pending.lock().unwrap().is_empty());
        outbound.recv().await.unwrap();
        let request_pending = pending.clone();
        let request_commands = commands.clone();
        let task = tokio::spawn(async move {
            dispatch(
                &request_commands,
                &request_pending,
                json!({"type":"get_state"}),
                Duration::from_secs(300),
            )
            .await
        });
        outbound.recv().await.unwrap();
        task.abort();
        let _ = task.await;
        assert!(pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn writer_reports_broken_pipe_and_skips_expired_commands() {
        let (commands, outbound) = mpsc::channel(2);
        let pending: Pending = Arc::new(StdMutex::new(HashMap::new()));
        commands
            .send(Outbound {
                value: json!({"type":"expired"}),
                pending_id: Some("expired".into()),
                control: None,
            })
            .await
            .unwrap();
        commands
            .send(Outbound {
                value: json!({"type":"stop"}),
                pending_id: None,
                control: None,
            })
            .await
            .unwrap();
        drop(commands);
        let mut bytes = Vec::new();
        write_commands(&mut bytes, outbound, pending.clone())
            .await
            .unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), "{\"type\":\"stop\"}\n");
        let (commands, outbound) = mpsc::channel(1);
        commands
            .send(Outbound {
                value: json!({"type":"stop"}),
                pending_id: None,
                control: None,
            })
            .await
            .unwrap();
        let (writer, reader) = tokio::io::duplex(64);
        drop(reader);
        assert!(write_commands(writer, outbound, pending)
            .await
            .unwrap_err()
            .contains("failed to write"));
    }

    #[tokio::test]
    async fn ready_frames_are_validated_bounded_and_have_a_deadline() {
        let mut valid = &b"{\"type\":\"ready\",\"protocol\":\"rpi\"}\n"[..];
        assert!(read_ready(&mut valid, Duration::from_secs(1)).await.is_ok());
        let mut invalid = &b"{\"type\":\"ready\",\"protocol\":\"other\"}\n"[..];
        assert!(read_ready(&mut invalid, Duration::from_secs(1))
            .await
            .is_err());
        let large = vec![b'x'; 1024 * 1024 + 1];
        let mut oversized = large.as_slice();
        assert!(read_ready(&mut oversized, Duration::from_secs(1))
            .await
            .is_err());
        assert_eq!(oversized.len(), 1);
        let (silent, _writer) = tokio::io::duplex(64);
        let mut silent = BufReader::new(silent);
        assert!(read_ready(&mut silent, Duration::from_millis(20))
            .await
            .unwrap_err()
            .contains("timed out"));
    }

    #[tokio::test]
    async fn oversized_replay_event_is_live_and_advances_the_boundary() {
        let (writer, _peer) = tokio::io::duplex(1024);
        let (host, events) = HostSession::test_connection(writer, 8);
        events.send_projected(json!({"type":"message_start"})).await;
        let mut live = host.subscribe();
        events
            .send_projected(json!({"type":"message_end","text":"x".repeat(replay::BYTE_BUDGET)}))
            .await;
        assert_eq!(live.recv().await.unwrap().seq, 2);
        assert_eq!(host.history_boundary().await.unwrap(), 2);

        let stale = crate::events::Subscription::new(&host, Some(1)).await;
        assert!(stale.gap && stale.replay.is_empty());
        assert!(matches!(
            host.map_history(1, |event| Ok::<_, ()>(Some(event.seq)))
                .await,
            Err(ReplayError::Gap)
        ));

        let resumed = crate::events::Subscription::new(&host, Some(2)).await;
        assert!(!resumed.gap && resumed.replay.is_empty());
        events.send_projected(json!({"type":"host_closed"})).await;
        let stream = crate::events::replay_stream(resumed.replay, resumed.receiver, resumed.after);
        futures_util::pin_mut!(stream);
        use futures_util::StreamExt as _;
        match stream.next().await {
            Some(crate::events::StreamItem::Event(event)) => {
                assert_eq!(event.seq, 3);
                assert_eq!(event.value["type"], "host_closed");
            }
            _ => panic!("expected the next live event after the oversized one"),
        }
        let (latest, gap, history) = host.buffered_replay(Some(2)).await;
        assert_eq!(latest, 3);
        assert!(!gap);
        assert_eq!(history[0].seq, 3);
    }

    #[tokio::test]
    async fn replay_history_bounds_retained_text_bytes() {
        let (writer, _peer) = tokio::io::duplex(1024);
        let (host, events) = HostSession::test_connection(writer, 8);
        let chunk = "x".repeat(128 * 1024);
        for _ in 0..256 {
            events
                .send_projected(
                    json!({"type":"message_start","message":{"role":"assistant","content":[]}}),
                )
                .await;
            events
                .send_projected(
                    json!({"type":"message_update","eventType":"text_delta","delta":chunk}),
                )
                .await;
        }
        let (latest, gap, history) = host.buffered_replay(Some(0)).await;
        assert_eq!(latest, 512);
        assert!(gap);
        let bytes: usize = history
            .iter()
            .filter_map(|event| event.value["delta"].as_str().map(str::len))
            .sum();
        assert!(
            bytes <= 8 * 1024 * 1024,
            "replay retained {bytes} bytes of text across {} events",
            history.len()
        );
    }
}
