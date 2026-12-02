//! Native plugin entry point for the stdio node lifecycle.
use crate::{
    NodeExtension, NodeFuture, NodeHost, NodeHostContext, NodeIdentityStore, NodeInstance,
};
use rpi_node_core::{
    CapabilityBinding, EventCursor, NodeError, NodeErrorCode, NodeEventStream, NodeManifest,
    NodeRequest, NodeResponse, NodeRole, NodeTransport, ProtocolBinding, PROTOCOL, VERSION,
};
use rpi_plugin_sdk::stdio::{InputLine, StdinLines};
use rpi_plugin_sdk::{EventTag, PluginApi, RuntimeActionId, StablePluginEvent, StbStringRef};
use serde_json::{json, Value};
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use tokio::{io::AsyncWriteExt, sync::watch};

mod service;

const FLAG: &str = "node";
const USAGE: &str = "Usage: rpi --node[=discovery|service|help]\n\
Default: report discovery readiness on stdout and wait for stdin to close.\n\
Service: supervise the local executable in RPI_NODE_SERVICE_EXECUTABLE.\n";
const OTHER_SERVICES: &[&str] = &["acp", "http", "mcp", "webserver", "web", "server", "webui"];

enum Mode {
    Discovery,
    Service,
    Help,
}

#[derive(Clone, Copy)]
struct Host(PluginApi);

impl Host {
    fn action(self, id: RuntimeActionId, args: Value) -> Option<Value> {
        let (code, body) = rpi_plugin_sdk::call_action!(self.0, id, &args.to_string());
        if code == 0 {
            serde_json::from_str(&body).ok()
        } else {
            None
        }
    }

    fn flag(self, name: &str) -> Option<Value> {
        self.action(RuntimeActionId::GetCliFlag, json!({"name":name}))
            .and_then(|value| value.get("value").cloned())
    }

    fn finish(self, code: i32) {
        let _ = self.action(
            RuntimeActionId::StdioLifecycle,
            json!({"op":"finish","exitCode":code}),
        );
    }
}

// The active loader registration retains its slot until its worker has joined.
static OWNER: Mutex<Option<Arc<Owner>>> = Mutex::new(None);
static NEXT_OWNER: AtomicUsize = AtomicUsize::new(1);

struct Owner {
    token: usize,
    host: Host,
    mode: Value,
    stop: watch::Sender<bool>,
    worker: Mutex<Worker>,
}

#[derive(Default)]
struct Worker {
    started: bool,
    thread: Option<thread::JoinHandle<()>>,
}

fn flag_is_on(value: &Value) -> bool {
    match value {
        Value::Bool(value) => *value,
        Value::String(value) => !value.trim().is_empty() && !value.eq_ignore_ascii_case("false"),
        _ => false,
    }
}

extern "C" fn start(_: StablePluginEvent, context: *mut c_void) -> i32 {
    rpi_plugin_sdk::guard_or(1, || start_owner(context as usize))
}

fn start_owner(token: usize) -> i32 {
    let Some(owner) = find_owner(token) else {
        return 0;
    };
    let mut worker = owner
        .worker
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let stop = owner.stop.subscribe();
    if worker.started || *stop.borrow() {
        return 0;
    }
    worker.started = true;
    let host = owner.host;
    for other in OTHER_SERVICES {
        if host.flag(other).as_ref().is_some_and(flag_is_on) {
            eprintln!("[rpi-node] --node cannot be combined with --{other}");
            host.finish(2);
            return 0;
        }
    }
    let mode = match &owner.mode {
        Value::Bool(true) => Mode::Discovery,
        Value::String(mode) if mode.eq_ignore_ascii_case("help") => Mode::Help,
        Value::String(mode) if mode == "discovery" || mode.eq_ignore_ascii_case("true") => {
            Mode::Discovery
        }
        Value::String(mode) if mode == "service" => Mode::Service,
        _ => {
            eprintln!("[rpi-node] unknown node mode. Use --node=help for usage.");
            host.finish(2);
            return 0;
        }
    };
    match thread::Builder::new()
        .name("rpi-node".into())
        .spawn(move || {
            let result = run_worker(mode, stop);
            if let Err(error) = &result {
                eprintln!("[rpi-node] {error}");
            }
            host.finish(i32::from(result.is_err()));
        }) {
        Ok(thread) => worker.thread = Some(thread),
        Err(error) => {
            eprintln!("[rpi-node] cannot start node worker: {error}");
            host.finish(1);
        }
    }
    0
}

type WorkerError = Box<dyn std::error::Error>;

fn run_worker(mode: Mode, mut stop: watch::Receiver<bool>) -> Result<(), WorkerError> {
    if *stop.borrow() {
        return Ok(());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        match mode {
            Mode::Help => return write_stdout(USAGE, &mut stop).await,
            Mode::Service => return service::run(&mut stop).await,
            Mode::Discovery => {}
        }
        let identity = NodeIdentityStore::new(identity_path()?).load_or_create()?;
        let node = NodeHost::start(&DiscoveryNode, identity).await?;
        let result = serve(&node, &mut stop).await;
        let shutdown = node.shutdown().await;
        result?;
        Ok(shutdown?)
    })
}

fn identity_path() -> Result<PathBuf, NodeError> {
    let agent = std::env::var_os("RPI_CODING_AGENT_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::home_dir().map(|home| home.join(".rpi/agent")))
        .ok_or_else(|| {
            NodeError::new(
                NodeErrorCode::Unavailable,
                "cannot resolve the rpi agent directory",
            )
        })?;
    Ok(agent.join("node").join("identity.json"))
}

async fn serve(node: &NodeHost, stop: &mut watch::Receiver<bool>) -> Result<(), WorkerError> {
    write_stdout(&node.ready_line()?, stop).await?;
    if *stop.borrow() {
        return Ok(());
    }
    tokio::select! {
        biased;
        _ = stop.changed() => Ok(()),
        result = wait_for_stdin_close() => result,
    }
}

async fn wait_for_stdin_close() -> Result<(), WorkerError> {
    // The SDK can poll Windows pipes and files, while a console read can block.
    #[cfg(windows)]
    if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        return std::future::pending().await;
    }
    loop {
        // This transport carries readiness only. Discard each bounded poll's
        // input so partial lines cannot accumulate while awaiting EOF.
        match StdinLines::default().poll_line() {
            Ok(InputLine::Eof) => return Ok(()),
            Ok(InputLine::Pending | InputLine::Line(_)) => {}
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {}
            // macOS poll reports POLLNVAL for /dev/null, and closed stdin also
            // has no stream to read. Windows NUL has no pollable input either.
            #[cfg(unix)]
            Err(error) if error.raw_os_error() == Some(libc::EBADF) => return Ok(()),
            #[cfg(windows)]
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return Ok(()),
            Err(error) => return Err(error.into()),
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn write_stdout(text: &str, stop: &mut watch::Receiver<bool>) -> Result<(), WorkerError> {
    if *stop.borrow() {
        return Ok(());
    }
    let mut output = rpi_stdio::stdout()?;
    let write = async {
        output.write_all(text.as_bytes()).await?;
        output.flush().await
    };
    tokio::select! {
        biased;
        _ = stop.changed() => Ok(()),
        result = tokio::time::timeout(Duration::from_secs(5), write) => Ok(result??),
    }
}

struct DiscoveryNode;

impl NodeExtension for DiscoveryNode {
    fn manifest(&self) -> NodeManifest {
        NodeManifest {
            extension_id: "rpi-node".into(),
            extension_version: env!("CARGO_PKG_VERSION").into(),
            protocol: PROTOCOL.into(),
            protocol_version: VERSION,
            roles: vec![NodeRole::Coordinator],
            bindings: vec![ProtocolBinding {
                protocol: PROTOCOL.into(),
                version: VERSION.to_string(),
                transport: NodeTransport::stdio(),
                descriptor: None,
            }],
            capabilities: Vec::new(),
        }
    }

    fn start(&self, _: NodeHostContext) -> NodeFuture<'_, Arc<dyn NodeInstance>> {
        Box::pin(async { Ok(Arc::new(DiscoveryNode) as Arc<dyn NodeInstance>) })
    }
}

impl NodeInstance for DiscoveryNode {
    fn capabilities(&self) -> Vec<CapabilityBinding> {
        Vec::new()
    }

    fn query(&self, _: NodeRequest) -> NodeFuture<'_, NodeResponse> {
        Box::pin(async {
            Err(NodeError::new(
                NodeErrorCode::Unsupported,
                "discovery node has no query capabilities",
            ))
        })
    }

    fn mutate(&self, _: NodeRequest) -> NodeFuture<'_, NodeResponse> {
        Box::pin(async {
            Err(NodeError::new(
                NodeErrorCode::Unsupported,
                "discovery node has no mutation capabilities",
            ))
        })
    }

    fn subscribe(&self, _: Option<EventCursor>) -> NodeEventStream {
        Box::pin(futures_util::stream::empty())
    }

    fn shutdown(&self) -> NodeFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

fn find_owner(token: usize) -> Option<Arc<Owner>> {
    OWNER
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
        .filter(|owner| owner.token == token)
        .cloned()
}

extern "C" fn begin_shutdown(context: *mut c_void) {
    rpi_plugin_sdk::guard_or((), || {
        if let Some(owner) = find_owner(context as usize) {
            owner.stop.send_replace(true);
        }
    });
}

extern "C" fn finish_shutdown(context: *mut c_void) -> i32 {
    rpi_plugin_sdk::guard_or(1, || {
        let Some(owner) = find_owner(context as usize) else {
            return 0;
        };
        owner.stop.send_replace(true);
        // Start holds this lock until it publishes the worker handle. Keep the
        // slot occupied until the worker has released the process streams.
        let mut worker = owner
            .worker
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(thread) = worker.thread.take() {
            let _ = thread.join();
        }
        let mut slot = OWNER.lock().unwrap_or_else(|error| error.into_inner());
        if slot
            .as_ref()
            .is_some_and(|current| current.token == owner.token)
        {
            *slot = None;
        }
        0
    })
}

extern "C" fn stop(_: StablePluginEvent, context: *mut c_void) -> i32 {
    finish_shutdown(context)
}

fn register(api: &PluginApi) -> i32 {
    let host = Host(*api);

    if let Some(register_flag) = api.register_flag {
        if register_flag(
            StbStringRef::from_str(FLAG),
            StbStringRef::from_str("Run local node discovery or supervise a node service"),
        ) != 0
        {
            return 1;
        }
    }

    let Some(mode) = host.flag(FLAG).filter(flag_is_on) else {
        return 0;
    };
    if host
        .action(RuntimeActionId::StdioLifecycle, json!({"op":"status"}))
        .is_none()
    {
        return 1;
    }
    let (Some(declare), Some(handler)) = (api.declare, api.register_event_handler) else {
        return 1;
    };
    #[allow(deprecated)] // `try_update` requires a newer Rust version.
    let Ok(token) = NEXT_OWNER.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
        next.checked_add(1)
    }) else {
        return 1;
    };
    // The host round-trips this token without dereferencing it. Reusing a
    // host pointer as the key would let a stale event address a new owner.
    let context = token as *mut c_void;
    // Older isolated hosts fall back to SessionShutdown. The shared Host
    // supplies loader cleanup even when registration fails or reloads.
    if let Some(lifecycle) = api.register_plugin_lifecycle {
        let code = lifecycle(begin_shutdown, finish_shutdown, context);
        if code != 0 {
            return code;
        }
    }
    for (tag, callback) in [
        (
            EventTag::SessionShutdown,
            stop as rpi_plugin_sdk::EventHandlerFn,
        ),
        (EventTag::SessionStart, start),
    ] {
        let code = handler(tag, callback, context);
        if code != 0 {
            return code;
        }
    }
    let mut slot = OWNER.lock().unwrap_or_else(|error| error.into_inner());
    if slot.is_some() {
        return 1;
    }
    if declare(StbStringRef::from_str(r#"{"ownsStdio":true}"#)) != 0 {
        eprintln!("[rpi-node] host rejected stdio ownership");
        return 1;
    }
    *slot = Some(Arc::new(Owner {
        token,
        host,
        mode,
        stop: watch::channel(false).0,
        worker: Mutex::new(Worker::default()),
    }));
    0
}

rpi_plugin_sdk::export_shared_plugin!(register);
