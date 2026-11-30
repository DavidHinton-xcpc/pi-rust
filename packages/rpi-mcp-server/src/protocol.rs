//! MCP stdio server: JSON-RPC 2.0 framing, request dispatch and tool mapping.
//!
//! Protocol output is the only thing written to stdout; diagnostics go to
//! stderr. `tools/call` runs in its own task so a `notifications/cancelled`
//! frame can still be read and forwarded to the native run while it is active.

use futures_util::{stream, Stream, StreamExt};
use rpi_extcore::host::{HostSession, SessionOptions};
use rpi_extcore::process::resolve_rpi_executable;
use rpi_extcore::run::{PromptRun, RunOutcome};
use rpi_plugin_sdk::stdio::{InputLine, StdinLines};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWrite;
use tokio::sync::{broadcast, mpsc, oneshot, watch, Semaphore};
use tokio::task::JoinSet;

const SUPPORTED_PROTOCOLS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// Whether a client-requested MCP protocol version is one we negotiate.
pub fn supports_protocol(version: &str) -> bool {
    SUPPORTED_PROTOCOLS.contains(&version)
}
const SERVER_NAME: &str = "rpi-mcp-server";

/// Transport frame bound. MCP has no length header, so a frame is one line.
pub const MAX_FRAME: usize = 16 * 1024 * 1024;
/// Concurrent `tools/call` ceiling; excess calls fail instead of queueing.
const MAX_CONCURRENT_CALLS: usize = 16;
/// Model-visible text bound per tool result.
const MAX_TOOL_TEXT: usize = 256 * 1024;
/// Bound for one `resources/read` body.
const MAX_RESOURCE_TEXT: usize = 256 * 1024;
/// Transcript resource: the session's committed messages.
const TRANSCRIPT_URI: &str = "rpi://session/transcript";
/// State resource: the native session state document.
const STATE_URI: &str = "rpi://session/state";
/// Messages requested for one transcript read.
const TRANSCRIPT_MESSAGES: usize = 200;
/// Approval titles reported back for one prompt.
const MAX_DENIED_APPROVALS: usize = 8;
/// Maximum number of queued outbound frames.
const OUTPUT_QUEUE: usize = 64;
/// How long a closed stdin keeps waiting for already-dispatched tool calls.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(600);
const OUTPUT_TIMEOUTS: rpi_stdio::WriteTimeouts = rpi_stdio::WriteTimeouts {
    live: Some(Duration::from_secs(30)),
    after_eof: Duration::from_secs(2),
};

#[derive(Debug, serde::Deserialize)]
struct Request {
    #[serde(default)]
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Option<Value>,
}

#[derive(Clone)]
pub struct ServerOptions {
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub bypass: bool,
    /// Explicit native session directory; `None` uses the native default.
    pub session_dir: Option<PathBuf>,
    /// Existing native session file to continue instead of starting a new one.
    pub saved_session: Option<PathBuf>,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            model: None,
            provider: None,
            bypass: false,
            session_dir: None,
            saved_session: None,
        }
    }
}

impl ServerOptions {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            ..Self::default()
        }
    }
}

/// One MCP server instance bound to exactly one native session.
pub struct McpServer {
    session: Arc<HostSession>,
    state: Mutex<ServerState>,
}

#[derive(Default)]
struct ServerState {
    initialized: bool,
    /// Keep the established one-prompt admission rule for MCP.
    prompt_claimed: bool,
    /// Dispatched tools, including requests whose tasks have not run yet.
    pending_tools: HashMap<Value, watch::Sender<bool>>,
    /// Resource URIs this client subscribed to.
    subscribed: HashSet<String>,
    /// One session-wide watcher that turns settlements into resource updates.
    watcher: Option<tokio::task::JoinHandle<()>>,
    /// Whether the client advertised the `elicitation` capability.
    elicitation: bool,
    /// Agent-to-client requests awaiting their response, keyed by our id.
    pending_client: HashMap<Value, oneshot::Sender<Value>>,
}

struct PromptClaim<'a>(&'a Mutex<ServerState>);

impl Drop for PromptClaim<'_> {
    fn drop(&mut self) {
        self.0.lock().expect("server state").prompt_claimed = false;
    }
}

struct PendingToolCall {
    server: Arc<McpServer>,
    id: Value,
}

impl Drop for PendingToolCall {
    fn drop(&mut self) {
        self.server
            .state
            .lock()
            .expect("server state")
            .pending_tools
            .remove(&self.id);
    }
}

struct PendingClientRequest<'a> {
    state: &'a Mutex<ServerState>,
    id: Value,
}

impl Drop for PendingClientRequest<'_> {
    fn drop(&mut self) {
        self.state
            .lock()
            .expect("server state")
            .pending_client
            .remove(&self.id);
    }
}

impl McpServer {
    pub async fn open(options: ServerOptions) -> Result<Self, String> {
        let session_id = uuid::Uuid::new_v4().to_string();
        let timings_dir = options.cwd.join(".rpi").join("mcp-timings");
        let session = HostSession::spawn_options(SessionOptions {
            executable: resolve_rpi_executable(),
            project: options.cwd.clone(),
            session_id,
            session_dir: options.session_dir,
            saved_session: options.saved_session,
            fork_source: None,
            timings_dir,
            model: options.model,
            provider: options.provider,
            permission_gate: !options.bypass,
            bypass: options.bypass,
            resources: None,
        })
        .await?;
        Ok(Self::from_session(session))
    }

    /// Wrap an existing native session. The caller keeps ownership of its
    /// lifecycle; `close()` still shuts it down.
    pub fn from_session(session: Arc<HostSession>) -> Self {
        Self {
            session,
            state: Mutex::new(ServerState::default()),
        }
    }

    pub async fn close(&self) {
        if let Some(watcher) = self.state.lock().expect("server state").watcher.take() {
            watcher.abort();
        }
        self.session.shutdown().await;
    }

    fn initialized(&self) -> bool {
        self.state.lock().expect("server state").initialized
    }

    fn initialize(&self, params: Option<Value>) -> Value {
        let requested = params
            .as_ref()
            .and_then(|value| value.get("protocolVersion"))
            .and_then(Value::as_str);
        let protocol_version = requested
            .filter(|value| SUPPORTED_PROTOCOLS.contains(value))
            .unwrap_or(SUPPORTED_PROTOCOLS[0]);
        let elicitation = params
            .as_ref()
            .and_then(|value| value.get("capabilities"))
            .and_then(|capabilities| capabilities.get("elicitation"))
            .is_some();
        {
            let mut state = self.state.lock().expect("server state");
            state.initialized = true;
            state.elicitation = elicitation;
        }
        json!({
            "protocolVersion": protocol_version,
            "capabilities": {
                "tools": {},
                "resources": {"subscribe": true, "listChanged": false}
            },
            "serverInfo": {"name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION")},
            "instructions": "Use rpi_prompt to run the rpi agent in the current workspace. \
                rpi://session/transcript and rpi://session/state expose its transcript and state."
        })
    }

    /// Ask the client something (MCP is bidirectional) and wait boundedly.
    async fn client_request(
        &self,
        method: &str,
        params: Value,
        deadline: Duration,
        out: &ReplySink,
    ) -> Option<Value> {
        if !out.supports_messages() {
            return None;
        }
        let id = Value::String(uuid::Uuid::new_v4().to_string());
        let (sender, receiver) = oneshot::channel();
        self.state
            .lock()
            .expect("server state")
            .pending_client
            .insert(id.clone(), sender);
        let _pending = PendingClientRequest {
            state: &self.state,
            id: id.clone(),
        };
        let frame = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        tokio::time::timeout(deadline, async {
            out.send(frame).await.ok()?;
            receiver.await.ok()
        })
        .await
        .ok()
        .flatten()
    }

    /// Route a client response to the request that is waiting for it.
    fn resolve_client_response(&self, frame: &Value) -> bool {
        let Some(id) = frame.get("id") else {
            return false;
        };
        let pending = self
            .state
            .lock()
            .expect("server state")
            .pending_client
            .remove(id);
        pending
            .map(|sender| sender.send(frame.clone()).is_ok())
            .unwrap_or(false)
    }

    fn claim_prompt(&self) -> Option<PromptClaim<'_>> {
        let mut state = self.state.lock().expect("server state");
        if state.prompt_claimed {
            return None;
        }
        state.prompt_claimed = true;
        Some(PromptClaim(&self.state))
    }

    fn register_tool_call(
        self: &Arc<Self>,
        id: &Value,
    ) -> Result<(PendingToolCall, watch::Receiver<bool>), RpcError> {
        if !matches!(id, Value::String(_) | Value::Number(_)) {
            return Err(RpcError::invalid_request(
                "request ID must be a string or number",
            ));
        }
        let mut state = self.state.lock().expect("server state");
        let std::collections::hash_map::Entry::Vacant(entry) =
            state.pending_tools.entry(id.clone())
        else {
            return Err(RpcError::invalid_request("duplicate tool request ID"));
        };
        let (signal, cancelled) = watch::channel(false);
        entry.insert(signal);
        Ok((
            PendingToolCall {
                server: self.clone(),
                id: id.clone(),
            },
            cancelled,
        ))
    }

    fn request_cancellation(&self, id: &Value) {
        if let Some(signal) = self
            .state
            .lock()
            .expect("server state")
            .pending_tools
            .get(id)
        {
            signal.send_replace(true);
        }
    }

    /// Methods answered without owning the native run.
    async fn handle_request(
        self: &Arc<Self>,
        method: &str,
        params: Option<Value>,
        notifications: &ReplySink,
    ) -> Result<Value, RpcError> {
        if (method.starts_with("tools/") || method.starts_with("resources/")) && !self.initialized()
        {
            return Err(RpcError::invalid_request("initialize must complete first"));
        }
        match method {
            "initialize" => Ok(self.initialize(params)),
            "ping" | "notifications/initialized" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": tool_definitions()})),
            "tools/call" => {
                if !self.initialized() {
                    return Err(RpcError::invalid_request("initialize must complete first"));
                }
                // Parsed here so a malformed call fails before the native run.
                parse_tool_call(params).map(|call| call.name)?;
                Err(RpcError::invalid_request(
                    "tools/call is dispatched asynchronously",
                ))
            }
            "resources/list" => Ok(json!({"resources": resource_definitions()})),
            "resources/read" => self.read_resource(params).await,
            "resources/subscribe" => self.subscribe_resource(params, notifications),
            "resources/unsubscribe" => self.unsubscribe_resource(params),
            other => Err(RpcError::method_not_found(other)),
        }
    }

    async fn read_resource(&self, params: Option<Value>) -> Result<Value, RpcError> {
        let uri = resource_uri(params)?;
        let (mime_type, text) = match uri.as_str() {
            TRANSCRIPT_URI => ("text/markdown", self.transcript().await?),
            STATE_URI => {
                let state = self.session.state().await.map_err(|error| {
                    RpcError::new(-32603, format!("state unavailable: {error}"))
                })?;
                ("application/json", state.to_string())
            }
            other => return Err(RpcError::unknown_resource(other)),
        };
        Ok(json!({
            "contents": [{
                "uri": uri,
                "mimeType": mime_type,
                "text": truncate(&text, MAX_RESOURCE_TEXT),
            }]
        }))
    }

    /// Render the committed transcript. Read-only: it never starts a run.
    async fn transcript(&self) -> Result<String, RpcError> {
        let response = self
            .session
            .send(json!({
                "type": "get_messages",
                "id": uuid::Uuid::new_v4().to_string(),
                "limit": TRANSCRIPT_MESSAGES,
            }))
            .await
            .map_err(|error| RpcError::new(-32603, format!("transcript unavailable: {error}")))?;
        if response["success"] != true {
            let error = response["error"]
                .as_str()
                .unwrap_or("native host refused get_messages");
            return Err(RpcError::new(
                -32603,
                format!("transcript unavailable: {error}"),
            ));
        }
        let messages = response["data"]["messages"].as_array();
        Ok(render_transcript(
            messages.map(Vec::as_slice).unwrap_or_default(),
        ))
    }

    fn subscribe_resource(
        self: &Arc<Self>,
        params: Option<Value>,
        out: &ReplySink,
    ) -> Result<Value, RpcError> {
        let uri = resource_uri(params)?;
        if !resource_definitions()
            .iter()
            .any(|resource| resource["uri"].as_str() == Some(uri.as_str()))
        {
            return Err(RpcError::unknown_resource(&uri));
        }
        // A single guard: re-locking here would deadlock the dispatcher.
        let mut state = self.state.lock().expect("server state");
        if state.watcher.is_none() {
            // Register the receiver before acknowledging the subscription.
            // An already-running native prompt can settle before the task is polled.
            let events = self.session.subscribe();
            let server = Arc::clone(self);
            let out = out.clone();
            state.watcher = Some(tokio::spawn(async move {
                server.watch_settlements(events, out).await
            }));
        }
        state.subscribed.insert(uri);
        Ok(json!({}))
    }

    fn unsubscribe_resource(&self, params: Option<Value>) -> Result<Value, RpcError> {
        let uri = resource_uri(params)?;
        self.state
            .lock()
            .expect("server state")
            .subscribed
            .remove(&uri);
        Ok(json!({}))
    }

    /// Notify subscribed resources whenever the native run settles, so a client
    /// re-reads the transcript instead of polling it.
    async fn watch_settlements(
        self: Arc<Self>,
        mut events: broadcast::Receiver<rpi_extcore::host::BufferedEvent>,
        out: ReplySink,
    ) {
        loop {
            match events.recv().await {
                Ok(event) if event.value["type"] == "agent_settled" => {}
                // Lost events may include the only settlement for a run.
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Ok(_) => continue,
                Err(broadcast::error::RecvError::Closed) => return,
            }
            let subscribed: Vec<String> = self
                .state
                .lock()
                .expect("server state")
                .subscribed
                .iter()
                .cloned()
                .collect();
            for uri in subscribed {
                let notification = json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/resources/updated",
                    "params": {"uri": uri},
                });
                if out.send(notification).await.is_err() {
                    return;
                }
            }
        }
    }

    async fn call_tool(
        self: &Arc<Self>,
        id: &Value,
        params: Option<Value>,
        out: &ReplySink,
        mut cancelled: watch::Receiver<bool>,
    ) {
        let call = match self.initialized() {
            true => parse_tool_call(params),
            false => Err(RpcError::invalid_request("initialize must complete first")),
        };
        let call = match call {
            Ok(call) => call,
            Err(error) => {
                let _ = send(out, error_response(id.clone(), error)).await;
                return;
            }
        };
        let is_run = matches!(call.name.as_str(), "rpi_prompt" | "rpi_compact");
        let was_cancelled = *cancelled.borrow();
        let result = if was_cancelled {
            Err(if is_run {
                "prompt cancelled"
            } else {
                "tool call cancelled"
            }
            .into())
        } else {
            let _claim = if call.name == "rpi_prompt" {
                let Some(claim) = self.claim_prompt() else {
                    let _ = send(
                        out,
                        error_response(
                            id.clone(),
                            RpcError::new(-32603, "another tool call is already driving the agent"),
                        ),
                    )
                    .await;
                    return;
                };
                Some(claim)
            } else {
                None
            };
            self.execute(call, out, &mut cancelled).await
        };
        let response = match result {
            Ok(value) => ok_response(id.clone(), tool_result(value, false)),
            Err(error) => ok_response(id.clone(), tool_result(json!({"error":error}), true)),
        };
        let _ = send(out, response).await;
    }

    async fn execute(
        self: &Arc<Self>,
        call: ToolCall,
        out: &ReplySink,
        cancelled: &mut watch::Receiver<bool>,
    ) -> Result<Value, String> {
        let arguments = call.arguments;
        match call.name.as_str() {
            "rpi_prompt" => {
                let message = string_argument(&arguments, "message")?;
                self.operation(Some(message), out, call.progress_token, cancelled)
                    .await
            }
            "rpi_state" => self.session.state().await,
            "rpi_available_models" => self.session.available_models().await,
            "rpi_thinking_levels" => self.session.available_thinking_levels().await,
            "rpi_set_model" => {
                let model = string_argument(&arguments, "model")?;
                self.session
                    .set_model(&model, arguments.get("provider").and_then(Value::as_str))
                    .await
                    .map(|_| json!({"updated":true}))
            }
            "rpi_set_thinking_level" => {
                let level = string_argument(&arguments, "level")?;
                self.session
                    .set_thinking_level(&level)
                    .await
                    .map(|_| json!({"updated":true}))
            }
            "rpi_compact" => {
                if !self.session.supports_command("compact") {
                    return Err("native host does not support compact".into());
                }
                self.operation(None, out, call.progress_token, cancelled)
                    .await
            }
            "rpi_abort" => self
                .session
                .abort_run()
                .await
                .map(|_| json!({"aborted":true})),
            // Not reachable: `parse_tool_call` rejects unknown tool names.
            other => Err(format!("unknown tool: {other}")),
        }
    }

    /// Translate a native dialog into `elicitation/create` when the client can
    /// answer one. `None` means "deny", which the caller turns into a response.
    async fn answer_dialog(
        &self,
        request_id: &str,
        event: &Value,
        out: &ReplySink,
    ) -> Option<Value> {
        if !self.state.lock().expect("server state").elicitation {
            return None;
        }
        let ui = event.get("ui")?;
        let schema = elicitation_schema(ui)?;
        let message = event["title"]
            .as_str()
            .filter(|title| !title.trim().is_empty())
            .unwrap_or("Approval required");
        let answer = self
            .client_request(
                "elicitation/create",
                json!({"message": message, "requestedSchema": schema}),
                rpi_extcore::dialogs::timeout(ui),
                out,
            )
            .await?;
        // A JSON-RPC response wraps the payload in `result`; an error or a
        // missing result is treated as a cancelled dialog.
        let payload = answer.get("result").cloned().unwrap_or(Value::Null);
        // `dialogs::answer` re-validates the choice against the dialog's own
        // options, so a client cannot invent an answer the agent never offered.
        Some(rpi_extcore::dialogs::answer(
            request_id,
            ui,
            &elicitation_answer(&payload),
        ))
    }

    async fn wait_for_host_close(&self) {
        // Subscribe first so closure between the snapshot and the wait is visible.
        let mut events = self.session.subscribe();
        if self.session.snapshot().await.status == "closed" {
            return;
        }
        loop {
            match events.recv().await {
                Ok(event) if event.value["type"] == "host_closed" => return,
                Err(broadcast::error::RecvError::Closed) => return,
                Err(broadcast::error::RecvError::Lagged(_))
                    if self.session.snapshot().await.status == "closed" =>
                {
                    return;
                }
                _ => {}
            }
        }
    }

    async fn operation(
        &self,
        message: Option<String>,
        out: &ReplySink,
        progress_token: Option<Value>,
        cancelled: &mut watch::Receiver<bool>,
    ) -> Result<Value, String> {
        let mut run = match message {
            Some(message) => self.session.begin_prompt(message).await?,
            None => self.session.begin_compaction(None).await?,
        };
        let drive = self.drive_operation(&mut run, out, progress_token);
        tokio::pin!(drive);
        // Only the request that owns the run lease can enqueue abort, after the
        // run command. Poll cancellation even while sending client progress.
        tokio::select! {
            biased;
            result = &mut drive => result,
            true = async { cancelled.wait_for(|flag| *flag).await.is_ok() } => {
                if self.session.abort_run().await.is_err() {
                    eprintln!("[rpi-mcp] failed to abort the cancelled run");
                }
                drive.await
            }
        }
    }

    /// Read progress until the native tracker observes authoritative settlement.
    async fn drive_operation(
        &self,
        run: &mut PromptRun,
        out: &ReplySink,
        progress_token: Option<Value>,
    ) -> Result<Value, String> {
        let mut text = ToolText::default();
        let progress_token = progress_token.filter(|_| out.supports_messages());
        let mut progress_chars = 0;
        let mut cancelled = false;
        let mut denied: Vec<String> = Vec::new();
        loop {
            let event = tokio::select! {
                biased;
                _ = run.cancellation.changed(), if !cancelled => {
                    cancelled = true;
                    continue;
                }
                event = run.events.recv() => event,
            };
            let event = match event {
                Ok(event) => event,
                Err(error @ broadcast::error::RecvError::Lagged(_)) => {
                    // Acceptance or settlement may be missing. Retire the host
                    // through core while this operation still owns the run lease.
                    self.session.terminate().await;
                    return Err(format!(
                        "native event stream failed: {error}; backend stopped"
                    ));
                }
                Err(error) => return Err(format!("native event stream failed: {error}")),
            };
            // A native dialog is answered through MCP `elicitation/create` when
            // the client advertised that capability; otherwise it is denied so
            // the run cannot stay pending forever.
            if event["type"] == "ui_dialog_request" {
                if cancelled {
                    continue;
                }
                if let Some(request_id) = event["requestId"].as_str() {
                    let title = event["title"]
                        .as_str()
                        .filter(|title| !title.trim().is_empty())
                        .unwrap_or("approval");
                    let answer = tokio::select! {
                        biased;
                        _ = run.cancellation.changed() => {
                            cancelled = true;
                            continue;
                        }
                        // Drop the client wait and let the tracker read native closure.
                        _ = self.wait_for_host_close() => continue,
                        answer = self.answer_dialog(request_id, &event, out) => answer,
                    };
                    let response = answer.unwrap_or_else(|| {
                        json!({
                            "type": "ui_dialog_response",
                            "requestId": request_id,
                            "cancelled": true,
                        })
                    });
                    if response["cancelled"] == Value::Bool(true)
                        && denied.len() < MAX_DENIED_APPROVALS
                    {
                        denied.push(title.to_string());
                    }
                    let _ = self.session.notify(response).await;
                }
                continue;
            }
            if event["type"] == "ui_dialog_closed" {
                continue;
            }
            let progress = run.tracker.observe(&event, cancelled);
            for delta in progress.deltas {
                if delta["kind"] != "text" {
                    continue;
                }
                let Some(chunk) = delta["text"].as_str() else {
                    continue;
                };
                text.push(chunk);
                if let Some(token) = &progress_token {
                    progress_chars += chunk.chars().count();
                    let notification = json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/progress",
                        "params": {
                            "progressToken": token,
                            "progress": progress_chars,
                            "message": "agent output",
                        },
                    });
                    let _ = send(out, notification).await;
                }
            }
            let Some(outcome) = progress.outcome else {
                continue;
            };
            return match outcome {
                Ok(RunOutcome::Cancelled) => Err("prompt cancelled".into()),
                Ok(outcome) => {
                    let mut result = json!({
                        "text": text.finish(),
                        "outcome": format_outcome(outcome),
                    });
                    if !denied.is_empty() {
                        let note = format!("\n\n[denied {} approval request(s)]", denied.len());
                        let text = result["text"].as_str().unwrap_or_default().to_string();
                        result["text"] = json!(format!("{text}{note}"));
                        result["deniedApprovals"] = json!(denied);
                    }
                    Ok(result)
                }
                Err(error) => Err(error),
            };
        }
    }
}

/// Serve MCP on the native session until stdin ends or `stop` fires.
pub async fn run(
    mut input: StdinLines,
    pending: Option<String>,
    stop: watch::Receiver<bool>,
    options: ServerOptions,
) -> i32 {
    let output = match rpi_stdio::stdout() {
        Ok(output) => output,
        Err(error) => {
            eprintln!("[rpi-mcp] cannot open stdout: {error}");
            return 1;
        }
    };
    let server = match McpServer::open(options).await {
        Ok(server) => Arc::new(server),
        Err(error) => {
            eprintln!("[rpi-mcp] failed to start native session: {error}");
            return 1;
        }
    };
    serve(server, move || input.poll_line(), pending, stop, output).await
}

/// Where the dispatcher can send a reply and any messages preceding it.
#[derive(Clone)]
pub(crate) enum ReplySink {
    Stdio(mpsc::Sender<Value>),
    Stream(broadcast::Sender<Value>),
    Json(broadcast::Sender<Value>),
}

impl ReplySink {
    fn supports_messages(&self) -> bool {
        !matches!(self, Self::Json(_))
    }

    async fn send(&self, value: Value) -> Result<(), ()> {
        match self {
            Self::Stdio(sender) => sender.send(value).await.map_err(|_| ()),
            Self::Stream(sender) | Self::Json(sender) => {
                sender.send(value).map(|_| ()).map_err(|_| ())
            }
        }
    }
}

pub(crate) struct Frame {
    pub text: String,
    pub reply_to: Option<ReplySink>,
}

impl Frame {
    fn stdio(text: String) -> Self {
        Self {
            text,
            reply_to: None,
        }
    }
}

/// Serve stdio with one serialized JSON-RPC frame per line.
pub async fn serve<W, F>(
    server: Arc<McpServer>,
    poll: F,
    pending: Option<String>,
    mut stop: watch::Receiver<bool>,
    out: W,
) -> i32
where
    W: AsyncWrite + Unpin + Send + 'static,
    F: FnMut() -> std::io::Result<InputLine>,
{
    let (sender, receiver) = mpsc::channel(OUTPUT_QUEUE);
    let (input_eof, eof_rx) = watch::channel(false);
    let mut writer = tokio::spawn(writer_task(out, receiver, eof_rx));
    let input = stream::unfold((poll, pending), |(mut poll, mut pending)| async move {
        let frame = next_stdio_frame(&mut pending, &mut poll)
            .await
            .transpose()?;
        Some((frame, (poll, pending)))
    });
    futures_util::pin_mut!(input);
    let stdio = ReplySink::Stdio(sender.clone());
    let mut calls = JoinSet::new();
    let input_end = tokio::select! {
        biased;
        _ = stopped(&mut stop) => InputEnd::Stopped,
        _ = sender.closed() => InputEnd::Failed,
        end = dispatch_input(&server, &stdio, &mut calls, &mut input) => end,
    };
    let mut code = i32::from(input_end == InputEnd::Failed);
    let mut drain_output = input_end == InputEnd::Eof;

    // EOF preserves already-dispatched results for clients still reading.
    // Neither a stalled output queue nor an explicit stop holds up cleanup.
    if drain_output {
        input_eof.send_replace(true);
        let drain = async { while calls.join_next().await.is_some() {} };
        tokio::select! {
            biased;
            _ = stopped(&mut stop) => drain_output = false,
            _ = sender.closed() => {},
            result = tokio::time::timeout(DRAIN_TIMEOUT, drain) => {
                if result.is_err() {
                    eprintln!("[rpi-mcp] in-flight calls did not settle; aborting them");
                }
            }
        }
    }
    if !drain_output {
        writer.abort();
    }
    close_dispatcher(&server, &mut calls).await;
    drop(stdio);
    drop(sender);

    let written = if drain_output {
        tokio::select! {
            result = &mut writer => result,
            _ = stopped(&mut stop) => {
                writer.abort();
                writer.await
            }
        }
    } else {
        writer.await
    };
    match written {
        Ok(Err(error)) => {
            eprintln!("[rpi-mcp] stdout write failed: {error}");
            code = 1;
        }
        Err(error) if !error.is_cancelled() => {
            eprintln!("[rpi-mcp] stdout task failed: {error}");
            code = 1;
        }
        _ => {}
    }
    code
}

/// Dispatch frames supplied by a channel transport.
pub(crate) async fn serve_frames(
    server: Arc<McpServer>,
    inbound: mpsc::Receiver<Frame>,
    mut stop: watch::Receiver<bool>,
    session_out: ReplySink,
) {
    let input = stream::unfold(inbound, |mut inbound| async move {
        let frame = inbound.recv().await?;
        Some((Ok(frame), inbound))
    });
    futures_util::pin_mut!(input);
    let mut calls = JoinSet::new();
    tokio::select! {
        biased;
        _ = stopped(&mut stop) => {}
        _ = dispatch_input(&server, &session_out, &mut calls, &mut input) => {}
    }
    close_dispatcher(&server, &mut calls).await;
}

async fn close_dispatcher(server: &McpServer, calls: &mut JoinSet<()>) {
    calls.shutdown().await;
    let _ = tokio::time::timeout(Duration::from_secs(1), server.session.abort_run()).await;
    server.close().await;
}

#[derive(PartialEq, Eq)]
enum InputEnd {
    Eof,
    Stopped,
    Failed,
}

async fn stopped(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|stopped| *stopped).await;
}

async fn dispatch_input(
    server: &Arc<McpServer>,
    session_out: &ReplySink,
    calls: &mut JoinSet<()>,
    input: &mut (impl Stream<Item = std::io::Result<Frame>> + Unpin),
) -> InputEnd {
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_CALLS));
    loop {
        while calls.try_join_next().is_some() {}
        let Frame {
            text: line,
            reply_to,
        } = match input.next().await {
            Some(Ok(frame)) => frame,
            None => return InputEnd::Eof,
            Some(Err(error)) => {
                eprintln!("[rpi-mcp] stdin error: {error}");
                return InputEnd::Failed;
            }
        };
        let sender = reply_to.as_ref().unwrap_or(session_out);
        if line.len() > MAX_FRAME {
            let response = error_response(
                Value::Null,
                RpcError::new(-32600, format!("frame exceeds the {MAX_FRAME} byte limit")),
            );
            if send(sender, response).await.is_err() {
                return InputEnd::Failed;
            }
            continue;
        }
        let parsed = serde_json::from_str::<Value>(&line);
        // A frame without a method is a response to an agent-to-client request
        // (elicitation, for example); unknown ids are dropped per JSON-RPC.
        if let Ok(value) = &parsed {
            if value.get("method").is_none() && value.get("id").is_some() {
                server.resolve_client_response(value);
                continue;
            }
        }
        let request = match serde_json::from_str::<Request>(&line) {
            Ok(request) => request,
            Err(error) => {
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": RpcError::parse_error(&error),
                });
                if send(sender, response).await.is_err() {
                    return InputEnd::Failed;
                }
                continue;
            }
        };
        if request
            .jsonrpc
            .as_deref()
            .is_some_and(|value| value != "2.0")
        {
            if let Some(id) = request.id {
                let response =
                    error_response(id, RpcError::invalid_request("jsonrpc must be \"2.0\""));
                if send(sender, response).await.is_err() {
                    return InputEnd::Failed;
                }
            }
            continue;
        }

        let Some(id) = request.id else {
            // Notifications never carry a response.
            if request.method == "notifications/cancelled" {
                if let Some(target) = request
                    .params
                    .as_ref()
                    .and_then(|params| params.get("requestId"))
                {
                    server.request_cancellation(target);
                }
            }
            continue;
        };

        if request.method == "tools/call" {
            let permit = match Arc::clone(&permits).try_acquire_owned() {
                Ok(permit) => permit,
                Err(_) => {
                    let response =
                        error_response(id, RpcError::new(-32603, "too many concurrent tool calls"));
                    if send(sender, response).await.is_err() {
                        return InputEnd::Failed;
                    }
                    continue;
                }
            };
            let (registration, cancelled) = match server.register_tool_call(&id) {
                Ok(request) => request,
                Err(error) => {
                    if send(sender, error_response(id, error)).await.is_err() {
                        return InputEnd::Failed;
                    }
                    continue;
                }
            };
            let sender = sender.clone();
            calls.spawn(async move {
                let _permit = permit;
                registration
                    .server
                    .call_tool(&id, request.params, &sender, cancelled)
                    .await;
            });
            continue;
        }

        let response = match server
            .handle_request(&request.method, request.params, session_out)
            .await
        {
            Ok(result) => ok_response(id, result),
            Err(error) => error_response(id, error),
        };
        if send(sender, response).await.is_err() {
            return InputEnd::Failed;
        }
    }
}

async fn writer_task<W: AsyncWrite + Unpin>(
    mut out: W,
    mut receiver: mpsc::Receiver<Value>,
    mut input_eof: watch::Receiver<bool>,
) -> std::io::Result<()> {
    while let Some(value) = receiver.recv().await {
        let mut line = value.to_string();
        line.push('\n');
        rpi_stdio::write_frame(&mut out, line.as_bytes(), &mut input_eof, OUTPUT_TIMEOUTS).await?;
    }
    Ok(())
}

/// Queue one outbound frame. A lost stdio reader stops the dispatcher.
async fn send(out: &ReplySink, value: Value) -> Result<(), ()> {
    let result = out.send(value).await;
    if matches!(out, ReplySink::Stdio(_)) {
        return result;
    }
    // Other requests can still use the dispatcher after one reader disconnects.
    Ok(())
}

async fn next_stdio_frame<F>(
    pending: &mut Option<String>,
    poll: &mut F,
) -> std::io::Result<Option<Frame>>
where
    F: FnMut() -> std::io::Result<InputLine>,
{
    loop {
        if let Some(line) = pending.take() {
            return Ok(Some(Frame::stdio(line)));
        }
        match poll()? {
            InputLine::Line(line) => return Ok(Some(Frame::stdio(line))),
            InputLine::Eof => return Ok(None),
            InputLine::Pending => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    }
}

#[derive(Debug)]
struct ToolCall {
    name: String,
    arguments: Map<String, Value>,
    progress_token: Option<Value>,
}

fn parse_tool_call(params: Option<Value>) -> Result<ToolCall, RpcError> {
    let params = params.ok_or_else(|| RpcError::invalid_params("params is required"))?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| RpcError::invalid_params("tools/call requires a tool name"))?;
    if !tool_definitions()
        .iter()
        .any(|tool| tool["name"].as_str() == Some(name))
    {
        return Err(RpcError::tool_not_found(name));
    }
    let arguments = match params.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(arguments)) => arguments.clone(),
        Some(_) => return Err(RpcError::invalid_params("arguments must be an object")),
    };
    let progress_token = params
        .get("_meta")
        .and_then(|meta| meta.get("progressToken"))
        .filter(|value| value.is_string() || value.is_number())
        .cloned();
    Ok(ToolCall {
        name: name.to_string(),
        arguments,
        progress_token,
    })
}

fn string_argument(arguments: &Map<String, Value>, key: &str) -> Result<String, String> {
    arguments
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("{key} must be a non-empty string"))
}

const TRUNCATED_TEXT_SUFFIX: &str = "\n[truncated]";

/// Retain the same UTF-8 prefix as truncating the complete MCP reply at settlement.
#[derive(Default)]
struct ToolText {
    prefix: String,
    truncated: bool,
}

impl ToolText {
    fn push(&mut self, chunk: &str) {
        if self.truncated {
            return;
        }
        let keep = text_prefix(chunk, MAX_TOOL_TEXT - self.prefix.len());
        self.prefix.push_str(keep);
        // Once a character falls outside the prefix, later chunks cannot fill
        // the remaining bytes without changing what the client sees.
        self.truncated = keep.len() < chunk.len();
    }

    fn finish(mut self) -> String {
        if self.truncated {
            self.prefix.push_str(TRUNCATED_TEXT_SUFFIX);
        }
        self.prefix
    }
}

fn text_prefix(text: &str, limit: usize) -> &str {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn truncate(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    format!("{}{TRUNCATED_TEXT_SUFFIX}", text_prefix(text, limit))
}

fn ok_response(id: Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

fn error_response(id: Value, error: RpcError) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":error})
}

fn tool_result(value: Value, is_error: bool) -> Value {
    let text = match &value {
        Value::String(text) => text.clone(),
        Value::Object(map) => map
            .get("text")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| value.to_string()),
        _ => value.to_string(),
    };
    json!({
        "content": [{"type":"text","text":truncate(&text, MAX_TOOL_TEXT)}],
        "isError": is_error,
        "structuredContent": value,
    })
}

fn format_outcome(outcome: RunOutcome) -> &'static str {
    match outcome {
        RunOutcome::Completed => "completed",
        RunOutcome::Cancelled => "cancelled",
        RunOutcome::TokenLimit => "token_limit",
    }
}

/// Build the elicitation form for a native dialog, or `None` when the dialog has
/// no answerable shape (a plain message, for instance).
fn elicitation_schema(ui: &Value) -> Option<Value> {
    match ui.get("kind").and_then(Value::as_str)? {
        "selector" => {
            let titles = rpi_extcore::dialogs::titles(ui)?;
            if titles.is_empty() {
                return None;
            }
            Some(json!({
                "type": "object",
                "properties": {
                    "choice": {"type": "string", "enum": titles, "title": "Answer"}
                },
                "required": ["choice"],
            }))
        }
        "input" => Some(json!({
            "type": "object",
            "properties": {"choice": {"type": "string", "title": "Answer"}},
            "required": ["choice"],
        })),
        _ => None,
    }
}

/// Convert an `elicitation/create` result into the native dialog answer shape.
fn elicitation_answer(result: &Value) -> Value {
    match result.get("action").and_then(Value::as_str) {
        Some("accept") => match result.pointer("/content/choice").and_then(Value::as_str) {
            Some(choice) if !choice.trim().is_empty() => json!({"answer": {"values": [choice]}}),
            _ => json!({"cancelled": true}),
        },
        _ => json!({"cancelled": true}),
    }
}

fn tool_definitions() -> Vec<Value> {
    vec![
        tool(
            "rpi_prompt",
            "Run the rpi agent for one prompt and return its settled text.",
            json!({
                "type":"object",
                "properties":{"message":{"type":"string","description":"Prompt for the rpi agent."}},
                "required":["message"]
            }),
        ),
        tool(
            "rpi_state",
            "Read the current native rpi session state.",
            object_schema(),
        ),
        tool(
            "rpi_available_models",
            "List models available to the native host.",
            object_schema(),
        ),
        tool(
            "rpi_thinking_levels",
            "List thinking levels available to the native host.",
            object_schema(),
        ),
        tool(
            "rpi_set_model",
            "Change the native rpi session model.",
            json!({
                "type":"object",
                "properties":{"model":{"type":"string"},"provider":{"type":"string"}},
                "required":["model"]
            }),
        ),
        tool(
            "rpi_set_thinking_level",
            "Change the native rpi thinking level.",
            json!({
                "type":"object",
                "properties":{"level":{"type":"string"}},
                "required":["level"]
            }),
        ),
        tool(
            "rpi_compact",
            "Compact the native context and return the summary; fails when the host cannot compact.",
            object_schema(),
        ),
        tool(
            "rpi_abort",
            "Abort the active native rpi run.",
            object_schema(),
        ),
    ]
}

fn resource_definitions() -> Vec<Value> {
    vec![
        json!({
            "uri": TRANSCRIPT_URI,
            "name": "Session transcript",
            "description": "Committed messages of this MCP session, rendered read-only.",
            "mimeType": "text/markdown",
        }),
        json!({
            "uri": STATE_URI,
            "name": "Session state",
            "description": "Native session state: model, thinking level, tools, context and queue.",
            "mimeType": "application/json",
        }),
    ]
}

fn resource_uri(params: Option<Value>) -> Result<String, RpcError> {
    params
        .as_ref()
        .and_then(|params| params.get("uri"))
        .and_then(Value::as_str)
        .filter(|uri| !uri.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| RpcError::invalid_params("uri is required"))
}

/// One bounded, read-only rendering of the committed messages.
fn render_transcript(messages: &[Value]) -> String {
    if messages.is_empty() {
        return "No messages yet.".to_string();
    }
    let mut out = String::new();
    for message in messages {
        let role = message["role"].as_str().unwrap_or("unknown");
        out.push_str("## ");
        out.push_str(role);
        out.push('\n');
        match &message["content"] {
            Value::String(text) => {
                out.push_str(text);
                out.push('\n');
            }
            Value::Array(blocks) => {
                for block in blocks {
                    match block["type"].as_str().unwrap_or_default() {
                        "text" => {
                            if let Some(text) = block["text"].as_str() {
                                out.push_str(text);
                                out.push('\n');
                            }
                        }
                        "image" => out.push_str("[image]\n"),
                        "thinking" => out.push_str("[thinking]\n"),
                        other if other.contains("tool") => {
                            let name = block["name"].as_str().unwrap_or("tool");
                            out.push_str(&format!("[{other}: {name}]\n"));
                        }
                        other => {
                            out.push_str(&format!("[{other}]\n"));
                        }
                    }
                }
            }
            Value::Null => out.push('\n'),
            other => {
                out.push_str(&other.to_string());
                out.push('\n');
            }
        }
        out.push('\n');
    }
    out.trim_end().to_string()
}

fn tool(name: &str, description: &str, input_schema: Value) -> Value {
    json!({"name":name,"description":description,"inputSchema":input_schema})
}

fn object_schema() -> Value {
    json!({"type":"object","properties":{}})
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
    fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(-32600, message)
    }
    fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(-32602, message)
    }
    fn method_not_found(method: &str) -> Self {
        Self::new(-32601, format!("method not found: {method}"))
    }
    fn unknown_resource(uri: &str) -> Self {
        Self::new(-32602, format!("unknown resource: {uri}"))
    }
    fn tool_not_found(tool: &str) -> Self {
        Self::new(-32602, format!("unknown tool: {tool}"))
    }
    fn parse_error(error: &serde_json::Error) -> Self {
        Self::new(-32700, format!("parse error: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_catalog_has_stable_native_tools() {
        let tools = tool_definitions();
        assert_eq!(tools.len(), 8);
        assert!(tools.iter().any(|tool| tool["name"] == "rpi_compact"));
        assert_eq!(tools[0]["name"], "rpi_prompt");
        assert_eq!(tools[0]["inputSchema"]["required"], json!(["message"]));
        for tool in &tools {
            assert_eq!(tool["inputSchema"]["type"], "object");
            assert!(!tool["description"].as_str().unwrap().is_empty());
        }
    }

    #[test]
    fn negotiates_supported_protocol_version() {
        assert!(SUPPORTED_PROTOCOLS.contains(&"2025-06-18"));
        assert!(SUPPORTED_PROTOCOLS.contains(&"2024-11-05"));
    }

    #[test]
    fn rejects_unknown_tools_and_bad_arguments() {
        let error = parse_tool_call(Some(json!({"name":"nope"}))).unwrap_err();
        assert_eq!(error.code, -32602);
        // Omitted arguments are an empty object; the tool validates them.
        let call = parse_tool_call(Some(json!({"name":"rpi_prompt"}))).unwrap();
        assert!(call.arguments.is_empty());
        let error = string_argument(&call.arguments, "message").unwrap_err();
        assert!(error.contains("non-empty string"), "{error}");
        let error = parse_tool_call(Some(json!({"name":"rpi_state","arguments":[]}))).unwrap_err();
        assert!(error.message.contains("object"));
    }

    #[test]
    fn accepts_structured_arguments_and_progress_token() {
        let call = parse_tool_call(Some(json!({
            "name":"rpi_prompt",
            "arguments":{"message":"hi"},
            "_meta":{"progressToken":"p1"}
        })))
        .unwrap();
        assert_eq!(call.name, "rpi_prompt");
        assert_eq!(call.arguments["message"], "hi");
        assert_eq!(call.progress_token, Some(json!("p1")));
    }

    #[tokio::test]
    async fn lost_native_run_events_retire_the_backend_before_releasing_the_run() {
        use tokio::io::{AsyncBufReadExt, BufReader, DuplexStream, Lines};
        use tokio::time::timeout;

        async fn read_frame(reader: &mut Lines<BufReader<DuplexStream>>) -> Value {
            let line = timeout(Duration::from_secs(2), reader.next_line())
                .await
                .expect("expected a protocol frame")
                .unwrap()
                .unwrap();
            serde_json::from_str(&line).unwrap()
        }

        for (tool, kind, arguments) in [
            ("rpi_prompt", "prompt", json!({"message":"start"})),
            ("rpi_compact", "compact", json!({})),
        ] {
            let (stdin, commands) = tokio::io::duplex(1024);
            let (session, events) = HostSession::test_connection_with_ready(
                stdin,
                4,
                json!({"type":"ready","protocol":"rpi","supportedCommands":["compact"]}),
            );
            let server = Arc::new(McpServer::from_session(session.clone()));
            let (output, client) = tokio::io::duplex(8192);
            let (send, mut requests) = mpsc::unbounded_channel::<String>();
            let (stop, stop_rx) = watch::channel(false);
            let serving = tokio::spawn(serve(
                server,
                move || {
                    Ok(requests
                        .try_recv()
                        .map_or(InputLine::Pending, InputLine::Line))
                },
                None,
                stop_rx,
                output,
            ));
            let send_frame = |frame: Value| send.send(frame.to_string()).unwrap();
            send_frame(
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                    "protocolVersion":"2025-06-18","capabilities":{"elicitation":{}}
                }}),
            );
            let mut replies = BufReader::new(client).lines();
            assert_eq!(read_frame(&mut replies).await["id"], 1);
            send_frame(
                json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                    "name":tool,"arguments":arguments
                }}),
            );

            let mut commands = BufReader::new(commands).lines();
            let command = read_frame(&mut commands).await;
            assert_eq!(command["type"], kind);
            events
                .send(json!({
                    "type":"response","id":command["id"],"success":true,"data":{"accepted":true},
                }))
                .unwrap();
            events.send_projected(json!({"type":"agent_start"})).await;
            events
                .send_projected(json!({
                    "type":"ui_dialog_request","requestId":"choice",
                    "ui":{"kind":"selector","options":["Allow","Deny"]}
                }))
                .await;
            let elicitation = read_frame(&mut replies).await;
            assert_eq!(elicitation["method"], "elicitation/create");

            // The adapter is waiting for its client. Force overflow before
            // allowing it to read the native broadcast again.
            for _ in 0..5 {
                events.send(json!({"type":"ordinary_event"})).unwrap();
            }
            send_frame(json!({"jsonrpc":"2.0","id":elicitation["id"],"result":{
                "action":"accept","content":{"choice":"Allow"}
            }}));
            let response = read_frame(&mut replies).await;
            assert_eq!(response["id"], 2);
            assert_eq!(response["result"]["isError"], true);
            let error = response["result"]["structuredContent"]["error"]
                .as_str()
                .unwrap();
            assert!(error.contains("lagged"), "{error}");
            assert_eq!(session.snapshot().await.status, "closed", "{error}");
            let error = session
                .begin_prompt("replacement".into())
                .await
                .err()
                .unwrap();
            assert!(error.contains("backend stopped"), "{error}");

            let _ = stop.send(true);
            timeout(Duration::from_secs(5), serving)
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn dropping_a_client_request_removes_its_reply_slot() {
        let (input, _native) = tokio::io::duplex(1024);
        let (session, _events) = HostSession::test_connection(input, 4);
        let server = McpServer::from_session(session);
        let (out, mut frames) = mpsc::channel(1);
        let out = ReplySink::Stdio(out);
        let mut request = Box::pin(server.client_request(
            "elicitation/create",
            json!({}),
            Duration::from_secs(30),
            &out,
        ));

        assert!(futures_util::poll!(&mut request).is_pending());
        let frame = frames.try_recv().unwrap();
        assert_eq!(server.state.lock().unwrap().pending_client.len(), 1);
        drop(request);
        assert!(server.state.lock().unwrap().pending_client.is_empty());
        assert!(!server.resolve_client_response(&json!({
            "jsonrpc":"2.0","id":frame["id"],"result":{"action":"accept"},
        })));
    }

    #[tokio::test]
    async fn cancelled_call_retains_its_claim_and_matches_only_the_typed_id() {
        let (input, _native) = tokio::io::duplex(1024);
        let (session, _events) = HostSession::test_connection(input, 4);
        let server = Arc::new(McpServer::from_session(session));

        let (number, number_cancelled) = server.register_tool_call(&json!(2)).unwrap();
        let (_string, string_cancelled) = server.register_tool_call(&json!("2")).unwrap();
        assert!(server.register_tool_call(&json!(2)).is_err());
        let claim = server.claim_prompt().unwrap();
        server.request_cancellation(&json!(2));
        assert!(*number_cancelled.borrow());
        assert!(!*string_cancelled.borrow());
        assert!(server.claim_prompt().is_none());
        drop(claim);
        drop(number);
        assert!(server.claim_prompt().is_some());
        let (_next, next_cancelled) = server.register_tool_call(&json!(2)).unwrap();
        assert!(!*next_cancelled.borrow());
    }

    #[tokio::test]
    async fn cancellation_reaches_native_while_progress_queue_is_full() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let (input, native) = tokio::io::duplex(1024);
        let mut commands = BufReader::new(native).lines();
        let (session, events) = HostSession::test_connection(input, 8);
        let server = McpServer::from_session(session);
        let (output, mut frames) = mpsc::channel(1);
        let out = ReplySink::Stdio(output.clone());
        out.send(Value::Null).await.unwrap();
        let (signal, mut cancelled) = watch::channel(false);
        let mut operation = Box::pin(server.operation(
            Some("fixture".into()),
            &out,
            Some(json!("progress")),
            &mut cancelled,
        ));

        assert!(futures_util::poll!(&mut operation).is_pending());
        let command: Value =
            serde_json::from_str(&commands.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(command["type"], "prompt");
        events.send(json!({"type":"response","id":command["id"],"success":true,"data":{"accepted":true}})).unwrap();
        events
            .send(json!({"type":"message_update","eventType":"text_delta","delta":"blocked"}))
            .unwrap();
        assert!(futures_util::poll!(&mut operation).is_pending());
        assert_eq!(output.capacity(), 0);

        signal.send_replace(true);
        assert!(futures_util::poll!(&mut operation).is_pending());
        let abort = tokio::time::timeout(Duration::from_secs(2), commands.next_line())
            .await
            .expect("abort must not wait for the client")
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&abort).unwrap()["type"],
            "abort"
        );
        events
            .send(json!({"type":"agent_settled","outcome":"aborted"}))
            .unwrap();
        assert_eq!(frames.recv().await, Some(Value::Null));
        assert_eq!(operation.await, Err("prompt cancelled".into()));
    }

    #[test]
    fn truncation_keeps_utf8_boundaries() {
        let text = "你好世界";
        assert_eq!(truncate(text, text.len()), text);
        let cut = truncate(text, 7);
        assert!(cut.ends_with("\n[truncated]"));
        assert!(cut.len() < text.len() + 13);
    }

    #[test]
    fn tool_text_keeps_the_same_prefix_for_every_chunk_boundary() {
        let prefix = "x".repeat(MAX_TOOL_TEXT - 2);
        let full = format!("{prefix}🌊tail");
        let expected = format!("{prefix}{TRUNCATED_TEXT_SUFFIX}");
        for split in [0, MAX_TOOL_TEXT - 2, MAX_TOOL_TEXT + 2, full.len()] {
            let mut result = ToolText::default();
            result.push(&full[..split]);
            result.push(&full[split..]);
            assert!(result.prefix.len() <= MAX_TOOL_TEXT);
            assert_eq!(result.finish(), expected);
        }
        let mut result = ToolText::default();
        let exact = "é".repeat(MAX_TOOL_TEXT / 2);
        result.push(&exact);
        result.push("");
        assert_eq!(result.finish(), exact);
    }

    #[test]
    fn tool_text_does_not_accumulate_more_bytes_after_its_prefix_is_full() {
        let mut result = ToolText::default();
        let chunk = "x".repeat(128 * 1024);
        for _ in 0..256 {
            result.push(&chunk);
            assert!(result.prefix.len() <= MAX_TOOL_TEXT);
        }
        assert_eq!(
            result.finish().len(),
            MAX_TOOL_TEXT + TRUNCATED_TEXT_SUFFIX.len()
        );
    }

    #[test]
    fn renders_transcripts_without_losing_structure() {
        let text = render_transcript(&[
            json!({"role":"user","content":"hello"}),
            json!({"role":"assistant","content":[
                {"type":"text","text":"hi"},
                {"type":"tool_use","name":"read"},
                {"type":"image"},
            ]}),
        ]);
        assert!(text.starts_with("## user\nhello"), "{text}");
        assert!(text.contains("## assistant\nhi"), "{text}");
        assert!(text.contains("[tool_use: read]"), "{text}");
        assert!(text.contains("[image]"), "{text}");
        assert_eq!(render_transcript(&[]), "No messages yet.");
    }

    #[test]
    fn resources_require_a_non_empty_uri() {
        assert!(resource_uri(None).is_err());
        assert!(resource_uri(Some(json!({"uri":"  "}))).is_err());
        assert_eq!(
            resource_uri(Some(json!({"uri":"rpi://session/state"}))).unwrap(),
            "rpi://session/state"
        );
        let error = resource_uri(Some(json!({}))).unwrap_err();
        assert_eq!(error.code, -32602);
    }

    #[tokio::test]
    async fn first_resource_subscription_captures_immediate_settlement() {
        let (stdin, _native) = tokio::io::duplex(1024);
        let (session, events) = HostSession::test_connection(stdin, 4);
        let server = Arc::new(McpServer::from_session(session));
        let (out, mut frames) = mpsc::channel(4);
        let out = ReplySink::Stdio(out);
        server
            .subscribe_resource(Some(json!({"uri": TRANSCRIPT_URI})), &out)
            .unwrap();

        // The watcher task has not run, but subscribe has already succeeded.
        events
            .send_projected(json!({"type":"agent_settled","outcome":"completed"}))
            .await;
        let update = tokio::time::timeout(Duration::from_millis(500), frames.recv()).await;
        server.close().await;
        let update = update.expect("the first settlement was missed").unwrap();
        assert_eq!(update["method"], "notifications/resources/updated");
        assert_eq!(update["params"]["uri"], TRANSCRIPT_URI);
    }

    #[tokio::test]
    async fn lagged_resource_watch_invalidates_a_possibly_stale_resource() {
        let (stdin, _native) = tokio::io::duplex(1024);
        let (session, events) = HostSession::test_connection(stdin, 4);
        let server = Arc::new(McpServer::from_session(session));
        let (out, mut frames) = mpsc::channel(4);
        let out = ReplySink::Stdio(out);
        server
            .subscribe_resource(Some(json!({"uri": STATE_URI})), &out)
            .unwrap();

        // Let the watcher subscribe and prove it has processed an event.
        tokio::task::yield_now().await;
        events
            .send_projected(json!({"type":"agent_settled","outcome":"completed"}))
            .await;
        let first = tokio::time::timeout(Duration::from_secs(2), frames.recv()).await;
        assert_eq!(first.unwrap().unwrap()["params"]["uri"], STATE_URI);

        events
            .send_projected(json!({"type":"agent_settled","outcome":"completed"}))
            .await;
        for _ in 0..5 {
            events.send_projected(json!({"type":"fixture_event"})).await;
        }
        let update = tokio::time::timeout(Duration::from_millis(500), frames.recv()).await;
        server.close().await;
        let update = update.expect("eviction hid the next settlement").unwrap();
        assert_eq!(update["method"], "notifications/resources/updated");
        assert_eq!(update["params"]["uri"], STATE_URI);
    }

    #[test]
    fn resource_catalog_covers_readable_uris() {
        let resources = resource_definitions();
        assert_eq!(resources.len(), 2);
        assert!(resources
            .iter()
            .any(|resource| resource["uri"] == TRANSCRIPT_URI));
        assert!(resources
            .iter()
            .any(|resource| resource["uri"] == STATE_URI));
    }

    #[test]
    fn tool_result_keeps_text_and_structured_content() {
        let result = tool_result(json!({"text":"done","outcome":"completed"}), false);
        assert_eq!(result["content"][0]["text"], "done");
        assert_eq!(result["isError"], false);
        assert_eq!(result["structuredContent"]["outcome"], "completed");
    }
}
