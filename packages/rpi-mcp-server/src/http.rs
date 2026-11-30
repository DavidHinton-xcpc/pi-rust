//! MCP Streamable HTTP transport.
//!
//! One HTTP session maps to one native session. Each session reuses the stdio
//! dispatcher: inbound frames arrive over a channel and every frame the
//! dispatcher writes is broadcast to the HTTP requests waiting on that session.

use crate::protocol::serve as serve_stdio;
use crate::protocol::MAX_FRAME;
use crate::{McpServer, ServerOptions};
use axum::{
    body::{Body, Bytes},
    extract::{
        ws::{close_code, CloseFrame, Message, WebSocket, WebSocketUpgrade},
        DefaultBodyLimit, RawQuery, State,
    },
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use futures_util::{SinkExt, StreamExt};
use rpi_plugin_sdk::stdio::InputLine;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io::{self, Write},
    net::SocketAddr,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::AsyncWrite,
    net::TcpListener,
    sync::{broadcast, mpsc, watch},
    time::Instant,
};

/// Endpoint that carries both client requests and server streams.
pub const ENDPOINT: &str = "/mcp";
/// Private bidirectional transport sharing the same HTTP session.
pub const WS_ENDPOINT: &str = "/mcp/ws";
/// Bound for one HTTP JSON-RPC body.
pub const MAX_BODY: usize = MAX_FRAME;
/// Sessions a single listener serves at once.
pub const DEFAULT_MAX_SESSIONS: usize = 8;
/// Idle session lifetime before it is retired.
const SESSION_IDLE: Duration = Duration::from_secs(15 * 60);
/// How long one POST waits for its own responses.
const REQUEST_DEADLINE: Duration = Duration::from_secs(600);
/// Bounded wait when stopping a session.
const STOP_DEADLINE: Duration = Duration::from_secs(5);
/// Retained SSE frames per stream; older events cannot be resumed.
const MAX_STREAM_EVENTS: usize = 512;
/// Retained JSON payload bytes per stream.
const MAX_STREAM_BYTES: usize = 8 * 1024 * 1024;
/// Retained SSE streams per session.
const MAX_STREAMS: usize = 16;

/// Small access/parse failure, converted to a response at the handler boundary.
#[derive(Debug)]
struct HttpError(StatusCode, String);

impl HttpError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self(status, message.into())
    }

    fn into_response(self) -> Response {
        (self.0, self.1).into_response()
    }
}

/// Creates the native session backing one HTTP session.
pub type SessionFactory =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<McpServer, String>> + Send>> + Send + Sync>;

#[derive(Clone, Debug)]
pub struct HttpOptions {
    /// `host:port` to bind. Non-loopback hosts require a token.
    pub bind: String,
    /// Bearer token required from every request when set.
    pub token: Option<String>,
    /// Extra allowed `Origin`/`Host` values, for example `https://ide.example`.
    pub allow_origins: Vec<String>,
    pub max_sessions: usize,
}

impl HttpOptions {
    pub fn new(bind: impl Into<String>) -> Self {
        Self {
            bind: bind.into(),
            token: None,
            allow_origins: Vec::new(),
            max_sessions: DEFAULT_MAX_SESSIONS,
        }
    }
}

/// One retained SSE event, addressable by `Last-Event-ID`.
struct StreamEntry {
    seq: u64,
    payload: Bytes,
}

/// Encode once for all SSE readers and stop before allocating an oversized copy.
fn encode_replay_payload(frame: &Value) -> Option<Bytes> {
    struct Bounded(Vec<u8>);

    impl Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > MAX_STREAM_BYTES - self.0.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MCP SSE frame exceeds replay budget",
                ));
            }
            let next_len = self.0.len() + bytes.len();
            if next_len > self.0.capacity() {
                let capacity = next_len.max(self.0.capacity() * 2).min(MAX_STREAM_BYTES);
                self.0.reserve_exact(capacity - self.0.len());
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut encoded = Bounded(Vec::new());
    serde_json::to_writer(&mut encoded, frame).ok()?;
    Some(Bytes::from(encoded.0.into_boxed_slice()))
}

#[derive(Default)]
struct StreamLog {
    entries: std::collections::VecDeque<StreamEntry>,
    next_seq: u64,
    bytes: usize,
    finished: bool,
}

impl StreamLog {
    fn has_gap(&self, cursor: u64) -> bool {
        cursor < self.next_seq
            && self
                .entries
                .front()
                .is_none_or(|oldest| cursor + 1 < oldest.seq)
    }
}

enum StreamRead {
    Event(u64, Bytes),
    Gap,
    Pending,
    Finished,
}

/// A server-initiated stream that outlives the connection that started it.
struct StreamState {
    id: String,
    log: Mutex<StreamLog>,
    /// Every reader watches the same version; `watch` wakes all readers instead
    /// of `Notify`'s single waiter, so concurrent resumes cannot strand one.
    wake: watch::Sender<u64>,
}

impl StreamState {
    fn new() -> Arc<Self> {
        let (wake, _) = watch::channel(0u64);
        Arc::new(Self {
            id: uuid::Uuid::new_v4().to_string(),
            log: Mutex::new(StreamLog::default()),
            wake,
        })
    }

    /// Append one frame, dropping the oldest retained events past the caps.
    fn append(&self, frame: Value) {
        let payload = encode_replay_payload(&frame);
        let mut log = self.log.lock().expect("stream log");
        log.next_seq += 1;
        if let Some(payload) = payload {
            while log.entries.len() >= MAX_STREAM_EVENTS
                || log.bytes > MAX_STREAM_BYTES - payload.len()
            {
                log.bytes -= log
                    .entries
                    .pop_front()
                    .expect("replay needs eviction")
                    .payload
                    .len();
            }
            log.bytes += payload.len();
            let seq = log.next_seq;
            log.entries.push_back(StreamEntry { seq, payload });
        } else {
            // The event cannot fit. Keep the retained window contiguous and
            // make missing this sequence observable even while the log is empty.
            log.entries.clear();
            log.bytes = 0;
        }
        drop(log);
        self.wake
            .send_modify(|version| *version = version.wrapping_add(1));
    }

    fn finish(&self) {
        self.log.lock().expect("stream log").finished = true;
        self.wake
            .send_modify(|version| *version = version.wrapping_add(1));
    }

    fn subscribe(&self) -> watch::Receiver<u64> {
        self.wake.subscribe()
    }

    /// Check continuity and copy one frame under the same lock.
    fn next_after(&self, cursor: u64) -> StreamRead {
        let log = self.log.lock().expect("stream log");
        if log.has_gap(cursor) {
            return StreamRead::Gap;
        }
        let index = log.entries.partition_point(|entry| entry.seq <= cursor);
        if let Some(entry) = log.entries.get(index) {
            StreamRead::Event(entry.seq, entry.payload.clone())
        } else if log.finished {
            StreamRead::Finished
        } else {
            StreamRead::Pending
        }
    }

    /// Whether the producer is still running.
    fn is_live(&self) -> bool {
        !self.log.lock().expect("stream log").finished
    }

    /// Start a fresh reader at the first available event.
    fn initial_cursor(&self) -> u64 {
        let log = self.log.lock().expect("stream log");
        log.entries
            .front()
            .map_or(log.next_seq, |first| first.seq - 1)
    }

    /// Whether `cursor` fell behind the retained window, so events are missing.
    fn is_gap(&self, cursor: u64) -> bool {
        self.log.lock().expect("stream log").has_gap(cursor)
    }
}

/// One HTTP session: its native server, inbound queue and outbound broadcast.
struct HttpSession {
    id: String,
    inbound: mpsc::Sender<String>,
    outbound: broadcast::Sender<Value>,
    stop: watch::Sender<bool>,
    last_used: AtomicU64,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    streams: Mutex<StreamRegistry>,
    /// Retained server notifications for `GET /mcp`, addressable by `Last-Event-ID`.
    notifications: Arc<StreamState>,
}

#[derive(Default)]
struct StreamRegistry {
    order: std::collections::VecDeque<String>,
    states: HashMap<String, Arc<StreamState>>,
}

impl StreamRegistry {
    /// Retain `state`, evicting the oldest stream past the per-session cap.
    fn insert(&mut self, state: Arc<StreamState>) {
        self.order.push_back(state.id.clone());
        self.states.insert(state.id.clone(), state);
        while self.order.len() > MAX_STREAMS {
            if let Some(oldest) = self.order.pop_front() {
                self.states.remove(&oldest);
            }
        }
    }
}

impl HttpSession {
    async fn spawn(server: McpServer) -> Arc<Self> {
        let server = Arc::new(server);
        let (inbound, mut inbound_rx) = mpsc::channel::<String>(64);
        let (outbound, _) = broadcast::channel::<Value>(256);
        let (stop, stop_rx) = watch::channel(false);
        let writer = BroadcastWriter {
            sender: outbound.clone(),
            buffer: Vec::new(),
        };
        let notification_log = StreamState::new();
        let _log_task = HttpSession::spawn_notification_log(
            outbound.subscribe(),
            Arc::clone(&notification_log),
            stop.subscribe(),
        );
        let task = tokio::spawn(async move {
            let poll = move || {
                Ok(match inbound_rx.try_recv() {
                    Ok(line) => InputLine::Line(line),
                    Err(mpsc::error::TryRecvError::Empty) => InputLine::Pending,
                    Err(mpsc::error::TryRecvError::Disconnected) => InputLine::Eof,
                })
            };
            let _ = serve_stdio(server, poll, None, stop_rx, writer).await;
        });
        Arc::new(Self {
            id: uuid::Uuid::new_v4().to_string(),
            inbound,
            outbound,
            stop,
            last_used: AtomicU64::new(now_ms()),
            task: Mutex::new(Some(task)),
            streams: Mutex::new(StreamRegistry::default()),
            notifications: notification_log.clone(),
        })
    }

    /// Copy server notifications into the retained log so a `GET /mcp` stream can
    /// replay them. Responses stay with the POST that asked for them.
    fn spawn_notification_log(
        mut outbound: broadcast::Receiver<Value>,
        log: Arc<StreamState>,
        mut stop: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                let frame = tokio::select! {
                    biased;
                    _ = session_ended(&mut stop) => break,
                    frame = outbound.recv() => frame,
                };
                match frame {
                    Ok(frame) if frame.get("method").is_some() => log.append(frame),
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        log.append(json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/message",
                            "params": {
                                "level": "error",
                                "data": format!("MCP notification stream lagged by {skipped} frames"),
                            },
                        }));
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            log.finish();
        })
    }

    fn touch(&self) {
        self.last_used.store(now_ms(), Ordering::Relaxed);
    }

    fn idle_for(&self) -> Duration {
        Duration::from_millis(now_ms().saturating_sub(self.last_used.load(Ordering::Relaxed)))
    }

    /// A session with an unfinished stream is never idle: a long prompt would
    /// otherwise be killed by the reaper while its client is still reading.
    fn has_live_stream(&self) -> bool {
        self.streams
            .lock()
            .expect("streams")
            .states
            .values()
            .any(|stream| stream.is_live())
    }

    fn is_reapable(&self) -> bool {
        self.idle_for() >= SESSION_IDLE && !self.has_live_stream()
    }

    async fn shutdown(&self) {
        self.stop.send_replace(true);
        let task = self.task.lock().expect("session task").take();
        if let Some(task) = task {
            let _ = tokio::time::timeout(STOP_DEADLINE, task).await;
        }
    }
}

async fn session_ended(stop: &mut watch::Receiver<bool>) {
    let _ = stop.wait_for(|closed| *closed).await;
}

/// Splits the dispatcher's byte stream into JSON frames on the session bus.
struct BroadcastWriter {
    sender: broadcast::Sender<Value>,
    buffer: Vec<u8>,
}

impl AsyncWrite for BroadcastWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.buffer.extend_from_slice(buf);
        while let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.buffer.drain(..=end).collect();
            let text = String::from_utf8_lossy(&line[..line.len() - 1]).to_string();
            if let Ok(value) = serde_json::from_str::<Value>(text.trim()) {
                let _ = self.sender.send(value);
            }
        }
        std::task::Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// One slot is held from the beginning of startup until the session is removed.
struct SessionSlot(Arc<AtomicUsize>);

impl SessionSlot {
    fn reserve(occupied: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        let mut count = occupied.load(Ordering::Relaxed);
        while count < limit {
            match occupied.compare_exchange_weak(
                count,
                count + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self(Arc::clone(occupied))),
                Err(observed) => count = observed,
            }
        }
        None
    }
}

impl Drop for SessionSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct SessionEntry {
    session: Arc<HttpSession>,
    _slot: SessionSlot,
}

#[derive(Clone)]
pub struct AppState {
    sessions: Arc<Mutex<HashMap<String, SessionEntry>>>,
    factory: SessionFactory,
    token: Option<String>,
    allow_origins: Arc<Vec<String>>,
    max_sessions: usize,
    occupied: Arc<AtomicUsize>,
}

impl AppState {
    fn session(&self, id: &str) -> Option<Arc<HttpSession>> {
        self.sessions
            .lock()
            .expect("sessions")
            .get(id)
            .map(|entry| Arc::clone(&entry.session))
    }

    async fn create(&self) -> Result<Arc<HttpSession>, HttpError> {
        // Reserve a slot before awaiting the (slow) native spawn, otherwise a
        // burst of `initialize` calls all pass the count check and start more
        // child processes than configured.
        let slot = SessionSlot::reserve(&self.occupied, self.max_sessions).ok_or_else(|| {
            HttpError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too many MCP sessions; close one with DELETE",
            )
        })?;
        let server = match (self.factory)().await {
            Ok(server) => server,
            Err(error) => {
                eprintln!("[rpi-mcp] failed to start native session: {error}");
                return Err(HttpError::new(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "could not start a native session",
                ));
            }
        };
        let session = HttpSession::spawn(server).await;
        let entry = SessionEntry {
            session: Arc::clone(&session),
            _slot: slot,
        };
        self.sessions
            .lock()
            .expect("sessions")
            .insert(session.id.clone(), entry);
        Ok(session)
    }

    async fn remove(&self, id: &str) -> bool {
        let session = self
            .sessions
            .lock()
            .expect("sessions")
            .remove(id)
            .map(|entry| entry.session);
        match session {
            Some(session) => {
                session.shutdown().await;
                true
            }
            None => false,
        }
    }

    async fn shutdown_all(&self) {
        let sessions: Vec<Arc<HttpSession>> = self
            .sessions
            .lock()
            .expect("sessions")
            .drain()
            .map(|(_, entry)| entry.session)
            .collect();
        for session in sessions {
            session.shutdown().await;
        }
    }

    /// Reject cross-origin browser access unless the origin is explicitly allowed.
    fn check_access(&self, headers: &HeaderMap) -> Result<(), HttpError> {
        if let Some(origin) = header(headers, "origin") {
            if !self.origin_allowed(origin) {
                return Err(HttpError::new(StatusCode::FORBIDDEN, "origin not allowed"));
            }
        }
        if let Some(host) = header(headers, "host") {
            if !self.host_allowed(host) {
                return Err(HttpError::new(StatusCode::FORBIDDEN, "host not allowed"));
            }
        }
        if let Some(token) = &self.token {
            let presented = header(headers, "authorization")
                .and_then(|value| value.strip_prefix("Bearer "))
                .map(str::trim)
                .unwrap_or_default();
            if !constant_time_eq(presented.as_bytes(), token.as_bytes()) {
                return Err(HttpError::new(
                    StatusCode::UNAUTHORIZED,
                    "invalid bearer token",
                ));
            }
        }
        Ok(())
    }

    fn origin_allowed(&self, origin: &str) -> bool {
        if origin.trim() == "null" {
            return false;
        }
        if self.allow_origins.iter().any(|value| value == origin) {
            return true;
        }
        authority_host(origin).is_some_and(is_loopback_host)
    }

    fn host_allowed(&self, host: &str) -> bool {
        // `Host` carries the port, so compare host names, not raw values.
        let Some(name) = authority_host(host) else {
            return false;
        };
        if is_loopback_host(name) {
            return true;
        }
        self.allow_origins
            .iter()
            .any(|allowed| authority_host(allowed) == Some(name))
    }
}

/// Compare secrets without leaking the matching prefix length through timing.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in left.iter().zip(right) {
        difference |= left ^ right;
    }
    difference == 0
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Strip scheme and path from an authority or URL and return its host.
fn authority_host(value: &str) -> Option<&str> {
    let value = value.trim();
    let after_scheme = match value.split_once("://") {
        Some((_, rest)) => rest,
        None => value,
    };
    let authority = after_scheme.split('/').next()?;
    if authority.is_empty() {
        return None;
    }
    // Drop userinfo and port, then unwrap IPv6 brackets.
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next()?
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    Some(host)
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim().to_ascii_lowercase();
    matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1")
        || host
            .parse::<std::net::IpAddr>()
            .map(|address| address.is_loopback())
            .unwrap_or(false)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

/// Parse one POST body into JSON-RPC frames.
fn parse_frames(body: &[u8]) -> Result<Vec<Value>, HttpError> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|_| HttpError::new(StatusCode::BAD_REQUEST, "body is not valid JSON"))?;
    match value {
        Value::Array(frames) => {
            if frames.is_empty() || frames.iter().any(|frame| !frame.is_object()) {
                return Err(HttpError::new(
                    StatusCode::BAD_REQUEST,
                    "empty or malformed batch",
                ));
            }
            Ok(frames)
        }
        frame if frame.is_object() => Ok(vec![frame]),
        _ => Err(HttpError::new(
            StatusCode::BAD_REQUEST,
            "expected a JSON-RPC object",
        )),
    }
}

fn is_request(frame: &Value) -> bool {
    frame.get("method").is_some() && frame.get("id").is_some()
}

fn wants_stream(frames: &[Value], headers: &HeaderMap) -> bool {
    let accepts_sse = header(headers, "accept")
        .map(|value| value.contains("text/event-stream"))
        .unwrap_or(false);
    accepts_sse
        && frames.iter().any(|frame| {
            frame.get("method").and_then(Value::as_str) == Some("tools/call")
                && frame.pointer("/params/name").and_then(Value::as_str) == Some("rpi_prompt")
        })
}

async fn handle_post(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    if let Err(error) = state.check_access(&headers) {
        return error.into_response();
    }
    if let Some(version) = header(&headers, "mcp-protocol-version") {
        if !crate::protocol::supports_protocol(version) {
            return (
                StatusCode::BAD_REQUEST,
                format!("unsupported MCP-Protocol-Version: {version}"),
            )
                .into_response();
        }
    }

    let session_header = header(&headers, "mcp-session-id");
    // Last-Event-ID selects replay before the request body is interpreted.
    // A malformed cursor must never fall through to a fresh dispatch.
    if let Some(raw_cursor) = headers.get("last-event-id") {
        let Some(resume) = raw_cursor.to_str().ok().and_then(parse_event_id) else {
            return (StatusCode::BAD_REQUEST, "invalid Last-Event-ID").into_response();
        };
        let Some(id) = session_header else {
            return (
                StatusCode::BAD_REQUEST,
                "mcp-session-id is required to resume",
            )
                .into_response();
        };
        let Some(session) = state.session(id) else {
            return (StatusCode::NOT_FOUND, "unknown or expired MCP session").into_response();
        };
        session.touch();
        return resume_stream(&session, resume, &state, &headers);
    }

    let frames = match parse_frames(&body) {
        Ok(frames) => frames,
        Err(error) => return error.into_response(),
    };
    let initializing = frames
        .iter()
        .any(|frame| frame.get("method").and_then(Value::as_str) == Some("initialize"));
    let session = match session_header {
        Some(id) if !initializing => match state.session(id) {
            Some(session) => session,
            None => {
                return (StatusCode::NOT_FOUND, "unknown or expired MCP session").into_response()
            }
        },
        // Re-initializing an existing session would reset native state while the
        // old child keeps running, so it is rejected instead of silently forked.
        Some(id) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("session {id} is already initialized; DELETE it to start over"),
            )
                .into_response()
        }
        None if initializing => match state.create().await {
            Ok(session) => session,
            Err(error) => return error.into_response(),
        },
        None => {
            return (
                StatusCode::BAD_REQUEST,
                "initialize must create the session first",
            )
                .into_response()
        }
    };
    session.touch();

    let ids: HashSet<Value> = frames
        .iter()
        .filter(|frame| is_request(frame))
        .map(|frame| frame["id"].clone())
        .collect();
    let stream_requested = wants_stream(&frames, &headers);

    let mut outbound = session.outbound.subscribe();
    let deadline = Instant::now() + REQUEST_DEADLINE;
    let mut stop = session.stop.subscribe();
    let forward = forward_frames(session.inbound.clone(), frames, deadline, stop.clone());
    if ids.is_empty() {
        // Notifications and responses only: 202 with no body.
        return match forward.await {
            Ok(()) => StatusCode::ACCEPTED.into_response(),
            Err(error) => with_cors(&state, &headers, error.into_response()),
        };
    }

    if stream_requested {
        let stream = StreamState::new();
        session
            .streams
            .lock()
            .expect("streams")
            .insert(Arc::clone(&stream));
        spawn_stream(Arc::clone(&stream), outbound, ids, deadline, stop, forward);
        return stream_response(&session.id, stream, 0, &state, &headers);
    }

    // Dispatch and drain together: a valid batch can produce more replies than
    // the outbound ring holds before its final request enters the queue.
    let responses = match tokio::try_join!(forward, gather(&mut outbound, ids, deadline, &mut stop))
    {
        Ok(((), responses)) => responses,
        Err(error) => return with_cors(&state, &headers, error.into_response()),
    };
    let body = match responses.len() {
        0 => Value::Null,
        1 => responses.into_iter().next().unwrap_or(Value::Null),
        _ => Value::Array(responses),
    };
    let mut response = axum::Json(body).into_response();
    response.headers_mut().insert(
        header::HeaderName::from_static("mcp-session-id"),
        header::HeaderValue::from_str(&session.id)
            .unwrap_or_else(|_| header::HeaderValue::from_static("invalid")),
    );
    with_cors(&state, &headers, response)
}

/// Echo CORS headers for an allowed browser origin; native clients ignore them.
fn with_cors(state: &AppState, headers: &HeaderMap, mut response: Response) -> Response {
    if let Some(origin) = header(headers, "origin") {
        if state.origin_allowed(origin) {
            insert_cors(response.headers_mut(), origin);
        }
    }
    response
}

/// Forward in request order under the same deadline used to gather replies.
async fn forward_frames(
    inbound: mpsc::Sender<String>,
    frames: Vec<Value>,
    deadline: Instant,
    mut stop: watch::Receiver<bool>,
) -> Result<(), HttpError> {
    let forward = async {
        for frame in frames {
            inbound.send(frame.to_string()).await.map_err(|_| {
                HttpError::new(StatusCode::SERVICE_UNAVAILABLE, "session is shutting down")
            })?;
        }
        Ok(())
    };
    tokio::select! {
        biased;
        _ = session_ended(&mut stop) => Err(HttpError::new(
            StatusCode::SERVICE_UNAVAILABLE, "session is shutting down",
        )),
        result = tokio::time::timeout_at(deadline, forward) => result.map_err(|_| {
            HttpError::new(StatusCode::GATEWAY_TIMEOUT, "timed out queuing MCP requests")
        })?,
    }
}

/// Read one dispatcher frame within the original request's deadline.
async fn recv_outbound(
    outbound: &mut broadcast::Receiver<Value>,
    deadline: Instant,
    stop: &mut watch::Receiver<bool>,
) -> Result<Value, HttpError> {
    let frame = tokio::select! {
        biased;
        _ = session_ended(stop) => Ok(Err(broadcast::error::RecvError::Closed)),
        frame = tokio::time::timeout_at(deadline, outbound.recv()) => frame,
    };
    match frame {
        Ok(Ok(frame)) => Ok(frame),
        Ok(Err(broadcast::error::RecvError::Lagged(skipped))) => Err(HttpError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("outbound stream lagged by {skipped} frames"),
        )),
        Ok(Err(broadcast::error::RecvError::Closed)) => Err(HttpError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "MCP session closed before all replies arrived",
        )),
        Err(_) => Err(HttpError::new(
            StatusCode::GATEWAY_TIMEOUT,
            "timed out waiting for MCP replies",
        )),
    }
}

/// Wait for one response per requested id, ignoring unrelated frames.
async fn gather(
    outbound: &mut broadcast::Receiver<Value>,
    ids: HashSet<Value>,
    deadline: Instant,
    stop: &mut watch::Receiver<bool>,
) -> Result<Vec<Value>, HttpError> {
    let mut pending = ids;
    let mut responses = Vec::new();
    while !pending.is_empty() {
        let frame = recv_outbound(outbound, deadline, stop).await?;
        if frame.get("method").is_some() {
            continue;
        }
        let Some(id) = frame.get("id") else {
            continue;
        };
        if pending.remove(id) {
            responses.push(frame);
        }
    }
    Ok(responses)
}

/// Drain the session's frames into a retained stream.
fn spawn_stream(
    stream: Arc<StreamState>,
    mut outbound: broadcast::Receiver<Value>,
    ids: HashSet<Value>,
    deadline: Instant,
    mut stop: watch::Receiver<bool>,
    forward: impl Future<Output = Result<(), HttpError>> + Send + 'static,
) {
    tokio::spawn(async move {
        let mut pending = ids;
        let drained = async {
            while !pending.is_empty() {
                let frame = recv_outbound(&mut outbound, deadline, &mut stop).await?;
                if frame.get("method").is_some() {
                    // Progress and other server messages stream as they arrive.
                    stream.append(frame);
                    continue;
                }
                let Some(id) = frame.get("id") else {
                    continue;
                };
                if pending.remove(id) {
                    stream.append(frame);
                }
            }
            Ok(())
        };
        if let Err(HttpError(_, message)) = tokio::try_join!(forward, drained) {
            for id in pending {
                stream.append(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32603,
                        "message": message,
                    },
                }));
            }
        }
        stream.finish();
    });
}

/// Resume a retained stream, or fail closed when its events are gone.
fn resume_stream(
    session: &Arc<HttpSession>,
    (stream_id, after): (String, u64),
    state: &AppState,
    headers: &HeaderMap,
) -> Response {
    let Some(stream) = session
        .streams
        .lock()
        .expect("streams")
        .states
        .get(&stream_id)
        .cloned()
    else {
        return (StatusCode::NOT_FOUND, "unknown or expired MCP stream").into_response();
    };
    replay_response(&session.id, stream, after, state, headers)
}

fn replay_response(
    session_id: &str,
    stream: Arc<StreamState>,
    after: u64,
    state: &AppState,
    headers: &HeaderMap,
) -> Response {
    let latest = stream.log.lock().expect("stream log").next_seq;
    if after > latest {
        return (StatusCode::NOT_FOUND, "unknown MCP event cursor").into_response();
    }
    if stream.is_gap(after) {
        // The gap is real: resuming would silently drop events.
        return (StatusCode::NOT_FOUND, "MCP stream events have expired").into_response();
    }
    stream_response(session_id, stream, after, state, headers)
}

/// Encode one retained stream as SSE, starting after `after`.
fn stream_response(
    session_id: &str,
    stream: Arc<StreamState>,
    after: u64,
    state: &AppState,
    headers: &HeaderMap,
) -> Response {
    let source = Arc::clone(&stream);
    let wake = source.subscribe();
    let body = futures_util::stream::try_unfold(
        (source, after, wake),
        |(stream, cursor, mut wake)| async move {
            loop {
                match stream.next_after(cursor) {
                    StreamRead::Event(seq, payload) => {
                        let header = format!("id: {}:{seq}\ndata: ", stream.id);
                        let mut chunk = Vec::with_capacity(header.len() + payload.len() + 2);
                        chunk.extend_from_slice(header.as_bytes());
                        chunk.extend_from_slice(&payload);
                        chunk.extend_from_slice(b"\n\n");
                        return Ok(Some((Bytes::from(chunk), (stream, seq, wake))));
                    }
                    StreamRead::Gap => {
                        return Err(std::io::Error::other("MCP stream events have expired"));
                    }
                    StreamRead::Finished => return Ok(None),
                    StreamRead::Pending => {
                        if wake.changed().await.is_err() {
                            return Ok(None);
                        }
                    }
                }
            }
        },
    );
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from_stream(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    if let Ok(value) = header::HeaderValue::from_str(session_id) {
        response
            .headers_mut()
            .insert(header::HeaderName::from_static("mcp-session-id"), value);
    }
    with_cors(state, headers, response)
}

/// `Last-Event-ID` values are `<stream>:<seq>`.
fn parse_event_id(raw: &str) -> Option<(String, u64)> {
    let (stream, seq) = raw.trim().rsplit_once(':')?;
    if stream.is_empty() {
        return None;
    }
    Some((stream.to_string(), seq.parse().ok()?))
}

async fn handle_delete(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(error) = state.check_access(&headers) {
        return error.into_response();
    }
    let Some(id) = header(&headers, "mcp-session-id").map(str::to_string) else {
        return (StatusCode::BAD_REQUEST, "mcp-session-id is required").into_response();
    };
    let response = if state.remove(&id).await {
        StatusCode::NO_CONTENT.into_response()
    } else {
        (StatusCode::NOT_FOUND, "unknown or expired MCP session").into_response()
    };
    with_cors(&state, &headers, response)
}

/// Browser preflight for an explicitly allowed origin.
async fn handle_options(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(error) = state.check_access(&headers) {
        return error.into_response();
    }
    let Some(origin) = header(&headers, "origin") else {
        return StatusCode::NO_CONTENT.into_response();
    };
    if !state.origin_allowed(origin) {
        return (StatusCode::FORBIDDEN, "origin not allowed").into_response();
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    insert_cors(response.headers_mut(), origin);
    response
}

fn insert_cors(headers: &mut HeaderMap, origin: &str) {
    // The allowed origin is reflected, so caches must key on it.
    headers.insert(header::VARY, header::HeaderValue::from_static("origin"));
    if let Ok(value) = header::HeaderValue::from_str(origin) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        header::HeaderValue::from_static("POST, DELETE, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        header::HeaderValue::from_static(
            "content-type, accept, authorization, mcp-session-id, mcp-protocol-version, last-event-id",
        ),
    );
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        header::HeaderValue::from_static("mcp-session-id"),
    );
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        header::HeaderValue::from_static("600"),
    );
}

async fn handle_get(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(error) = state.check_access(&headers) {
        return error.into_response();
    }
    let Some(id) = header(&headers, "mcp-session-id").map(str::to_string) else {
        return (
            StatusCode::BAD_REQUEST,
            "mcp-session-id is required for the standalone stream",
        )
            .into_response();
    };
    let Some(session) = state.session(&id) else {
        return (StatusCode::NOT_FOUND, "unknown or expired MCP session").into_response();
    };
    session.touch();
    let after = if let Some(raw_cursor) = headers.get("last-event-id") {
        let Some((stream_id, seq)) = raw_cursor.to_str().ok().and_then(parse_event_id) else {
            return (StatusCode::BAD_REQUEST, "invalid Last-Event-ID").into_response();
        };
        if stream_id != session.notifications.id {
            return resume_stream(&session, (stream_id, seq), &state, &headers);
        }
        seq
    } else {
        session.notifications.initial_cursor()
    };
    replay_response(
        &session.id,
        Arc::clone(&session.notifications),
        after,
        &state,
        &headers,
    )
}

async fn reap_idle(state: AppState) {
    let mut ticker = tokio::time::interval(Duration::from_secs(60));
    loop {
        ticker.tick().await;
        let expired: Vec<String> = state
            .sessions
            .lock()
            .expect("sessions")
            .iter()
            .filter(|(_, entry)| entry.session.is_reapable())
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            eprintln!("[rpi-mcp] retiring idle MCP session");
            state.remove(&id).await;
        }
    }
}

fn router(state: AppState) -> Router {
    Router::new()
        .route(
            ENDPOINT,
            post(handle_post)
                .get(handle_get)
                .delete(handle_delete)
                .options(handle_options),
        )
        // Private extension: MCP clients use POST, but our own clients can keep
        // one bidirectional socket on the same native session.
        .route(WS_ENDPOINT, get(handle_websocket))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(state)
}

/// Upgrade path for the private WebSocket transport (not an MCP transport).
async fn handle_websocket(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
    upgrade: WebSocketUpgrade,
) -> Response {
    if let Err(error) = state.check_access(&headers) {
        return error.into_response();
    }
    let requested = query
        .as_deref()
        .and_then(|query| query_param(query, "session"));
    let session = match requested {
        Some(id) => match state.session(&id) {
            Some(session) => session,
            None => {
                return (StatusCode::NOT_FOUND, "unknown or expired MCP session").into_response()
            }
        },
        None => match state.create().await {
            Ok(session) => session,
            Err(error) => return error.into_response(),
        },
    };
    session.touch();
    let outbound = session.outbound.subscribe();
    let inbound = session.inbound.clone();
    let session_id = session.id.clone();
    upgrade
        .max_message_size(MAX_BODY)
        .on_upgrade(move |socket| pump(socket, session_id, inbound, outbound, session))
}

/// Bridge one socket onto the session's dispatcher queues.
async fn pump(
    socket: WebSocket,
    session_id: String,
    inbound: mpsc::Sender<String>,
    mut outbound: broadcast::Receiver<Value>,
    session: Arc<HttpSession>,
) {
    let mut stop = session.stop.subscribe();
    let conversation = async {
        let (mut sink, mut stream) = socket.split();
        // Announce the handle first so a client can reattach after a reconnect.
        let hello = json!({
            "jsonrpc": "2.0",
            "method": "rpi/session",
            "params": {"sessionId": session_id},
        });
        if sink
            .send(Message::Text(hello.to_string().into()))
            .await
            .is_err()
        {
            return;
        }
        loop {
            tokio::select! {
                incoming = stream.next() => match incoming {
                    Some(Ok(Message::Text(text))) => {
                        session.touch();
                        if inbound.send(text.to_string()).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        session.touch();
                        if let Ok(text) = String::from_utf8(bytes.to_vec()) {
                            let _ = inbound.send(text).await;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(_)) => continue,
                },
                outgoing = outbound.recv() => match outgoing {
                    Ok(value) => {
                        if sink.send(Message::Text(value.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        let _ = sink
                            .send(Message::Close(Some(CloseFrame {
                                code: close_code::ERROR,
                                reason: format!("MCP outbound stream lost {skipped} frames").into(),
                            })))
                            .await;
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            }
        }
        let _ = sink.close().await;
    };
    tokio::select! {
        biased;
        _ = session_ended(&mut stop) => {}
        () = conversation => {}
    }
}

fn query_param(query: &str, name: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name && !value.is_empty()).then(|| value.to_string())
    })
}

/// Serve Streamable HTTP on a bound listener until the task is dropped.
pub async fn serve_listener(
    listener: TcpListener,
    options: HttpOptions,
    factory: SessionFactory,
) -> Result<(), String> {
    serve_listener_until(listener, options, factory, std::future::pending()).await
}

/// Serve until `shutdown` resolves, then stop every session before returning.
pub async fn serve_listener_until<S>(
    listener: TcpListener,
    options: HttpOptions,
    factory: SessionFactory,
    shutdown: S,
) -> Result<(), String>
where
    S: Future<Output = ()> + Send + 'static,
{
    let state = AppState {
        sessions: Arc::new(Mutex::new(HashMap::new())),
        factory,
        token: options.token.clone(),
        allow_origins: Arc::new(options.allow_origins.clone()),
        max_sessions: options.max_sessions.max(1),
        occupied: Arc::new(AtomicUsize::new(0)),
    };
    let reaper = tokio::spawn(reap_idle(state.clone()));
    let app = router(state.clone());
    let mut serving = tokio::spawn(async move { axum::serve(listener, app).await });
    let result = tokio::select! {
        joined = &mut serving => match joined {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(error.to_string()),
            Err(error) => Err(format!("listener task failed: {error}")),
        },
        _ = shutdown => {
            eprintln!("[rpi-mcp] stopping MCP HTTP");
            serving.abort();
            Ok(())
        }
    };
    reaper.abort();
    // Sessions own native children, so they are stopped before we return.
    state.shutdown_all().await;
    result
}

/// Bind `options.bind` and serve until the task is dropped.
pub async fn serve(options: HttpOptions, server: ServerOptions) -> Result<(), String> {
    serve_until(options, server, std::future::pending()).await
}

/// Bind and serve until `shutdown` resolves.
pub async fn serve_until<S>(
    options: HttpOptions,
    server: ServerOptions,
    shutdown: S,
) -> Result<(), String>
where
    S: Future<Output = ()> + Send + 'static,
{
    let factory: SessionFactory = Arc::new(move || {
        let server = server.clone();
        Box::pin(async move { McpServer::open(server).await })
    });
    serve_with_factory_until(options, factory, shutdown).await
}

pub async fn serve_with_factory(
    options: HttpOptions,
    factory: SessionFactory,
) -> Result<(), String> {
    serve_with_factory_until(options, factory, std::future::pending()).await
}

pub async fn serve_with_factory_until<S>(
    options: HttpOptions,
    factory: SessionFactory,
    shutdown: S,
) -> Result<(), String>
where
    S: Future<Output = ()> + Send + 'static,
{
    let address: SocketAddr = options.bind.parse().map_err(|_| {
        format!(
            "invalid --http address `{}`; expected host:port",
            options.bind
        )
    })?;
    if !address.ip().is_loopback() && options.token.is_none() {
        return Err(format!(
            "refusing to bind {address} without --token (MCP HTTP has no transport encryption)"
        ));
    }
    let listener = TcpListener::bind(address)
        .await
        .map_err(|error| format!("cannot bind {address}: {error}"))?;
    let local = listener
        .local_addr()
        .map_err(|error| format!("cannot read the bound address: {error}"))?;
    eprintln!("[rpi-mcp] MCP HTTP listening on http://{local}{ENDPOINT}");
    serve_listener_until(listener, options, factory, shutdown).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                header::HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    fn state(token: Option<&str>, origins: &[&str]) -> AppState {
        AppState {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            factory: Arc::new(|| Box::pin(async { Err("unused".to_string()) })),
            token: token.map(str::to_string),
            allow_origins: Arc::new(origins.iter().map(|value| value.to_string()).collect()),
            max_sessions: 2,
            occupied: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[tokio::test]
    async fn cancelled_session_creation_returns_the_slot() {
        let mut state = state(None, &[]);
        state.max_sessions = 1;
        let attempts = AtomicUsize::new(0);
        state.factory = Arc::new(move || {
            if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                return Box::pin(std::future::pending());
            }
            Box::pin(async {
                let (stdin, _peer) = tokio::io::duplex(4096);
                let (host, _events) = rpi_extcore::host::HostSession::test_connection(stdin, 4);
                Ok(McpServer::from_session(host))
            })
        });
        let mut cancelled = Box::pin(state.create());
        assert!(futures_util::poll!(cancelled.as_mut()).is_pending());
        drop(cancelled);

        let result = state.create().await;
        assert!(
            result.is_ok(),
            "new session was refused after cancellation: {:?}",
            result.err().map(|error| error.0)
        );
        state.shutdown_all().await;
    }

    #[test]
    fn loopback_hosts_and_origins_are_allowed() {
        let state = state(None, &[]);
        assert!(state.host_allowed("127.0.0.1:3030"));
        assert!(state.host_allowed("localhost:3030"));
        assert!(state.host_allowed("[::1]:3030"));
        assert!(!state.host_allowed("evil.example"));
        assert!(state.origin_allowed("http://localhost:5173"));
        assert!(state.origin_allowed("http://127.0.0.1:3030"));
        assert!(!state.origin_allowed("https://evil.example"));
        assert!(!state.origin_allowed("null"));
    }

    #[test]
    fn explicit_origins_extend_the_loopback_policy() {
        let state = state(None, &["https://ide.example"]);
        assert!(state.origin_allowed("https://ide.example"));
        assert!(state.host_allowed("ide.example"));
        assert!(!state.origin_allowed("https://other.example"));
    }

    #[test]
    fn event_ids_carry_a_stream_and_sequence() {
        assert_eq!(
            parse_event_id("stream-1:42"),
            Some(("stream-1".to_string(), 42))
        );
        assert_eq!(
            parse_event_id("  stream-1:7 "),
            Some(("stream-1".to_string(), 7))
        );
        assert_eq!(parse_event_id("stream-1"), None);
        assert_eq!(parse_event_id(":7"), None);
        assert_eq!(parse_event_id("stream-1:not-a-number"), None);
    }

    #[test]
    fn a_reader_behind_the_window_is_detected() {
        let stream = StreamState::new();
        assert!(!stream.is_gap(0), "an empty log has no gap");
        for index in 0..(MAX_STREAM_EVENTS + 5) {
            stream.append(json!(index));
        }
        // The oldest retained event is 6, so a cursor of 4 misses 5.
        assert!(stream.is_gap(4));
        assert!(!stream.is_gap(5));
        assert!(!stream.is_gap(100));
    }

    async fn get_with_notifications(count: usize) -> (AppState, Arc<HttpSession>, HeaderMap) {
        let mut state = state(None, &[]);
        state.factory = Arc::new(|| {
            Box::pin(async {
                let (stdin, _peer) = tokio::io::duplex(4096);
                let (host, _events) = rpi_extcore::host::HostSession::test_connection(stdin, 4);
                Ok(McpServer::from_session(host))
            })
        });
        let session = state.create().await.expect("fixture session");
        for index in 0..count {
            session.notifications.append(json!({
                "method":"notifications/resources/updated",
                "params":{"uri":format!("rpi://session/transcript/{index}")}
            }));
        }
        let headers = headers(&[("mcp-session-id", &session.id)]);
        (state, session, headers)
    }

    #[tokio::test]
    async fn standalone_get_resumes_from_its_actual_event_id() {
        let (state, _session, mut headers) = get_with_notifications(2).await;
        let response = handle_get(State(state.clone()), headers.clone()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut source = response.into_body().into_data_stream();
        let first = source.next().await.unwrap().unwrap();
        let cursor = std::str::from_utf8(&first).unwrap().lines().next().unwrap();
        let cursor = cursor.strip_prefix("id: ").unwrap();
        headers.insert(
            "last-event-id",
            header::HeaderValue::from_str(cursor).unwrap(),
        );
        drop(source);

        let response = handle_get(State(state.clone()), headers).await;
        assert_eq!(response.status(), StatusCode::OK);
        let next = response
            .into_body()
            .into_data_stream()
            .next()
            .await
            .unwrap()
            .unwrap();
        let next_id = format!("id: {}:2\n", parse_event_id(cursor).unwrap().0);
        assert!(
            next.starts_with(next_id.as_bytes()),
            "unexpected replay: {next:?}"
        );
        state.shutdown_all().await;
    }

    #[tokio::test]
    async fn standalone_get_without_a_cursor_can_open_after_eviction() {
        let (state, session, mut headers) = get_with_notifications(MAX_STREAM_EVENTS + 5).await;
        let fresh = handle_get(State(state.clone()), headers.clone()).await;
        assert_eq!(fresh.status(), StatusCode::OK);
        let first = fresh
            .into_body()
            .into_data_stream()
            .next()
            .await
            .unwrap()
            .unwrap();
        assert!(first.starts_with(format!("id: {}:6\n", session.notifications.id).as_bytes()));

        let evicted = format!("{}:4", session.notifications.id);
        headers.insert(
            "last-event-id",
            header::HeaderValue::from_str(&evicted).unwrap(),
        );
        let stale = handle_get(State(state.clone()), headers).await;
        assert_eq!(stale.status(), StatusCode::NOT_FOUND);
        state.shutdown_all().await;
    }

    #[tokio::test]
    async fn open_sse_response_errors_if_its_next_frame_is_evicted() {
        let stream = StreamState::new();
        let mut body = stream_response(
            "session",
            stream.clone(),
            0,
            &state(None, &[]),
            &HeaderMap::new(),
        )
        .into_body()
        .into_data_stream();

        stream.append(json!({"method": "notifications/progress"}));
        let first = body.next().await.unwrap().unwrap();
        assert!(first.starts_with(format!("id: {}:1\n", stream.id).as_bytes()));
        for id in 2..=MAX_STREAM_EVENTS + 2 {
            stream.append(json!({"id": id, "result": {}}));
        }
        stream.finish();
        let frame = body
            .next()
            .await
            .expect("an evicted cursor must signal an error");
        assert!(
            frame.is_err(),
            "stream jumped past an evicted frame: {frame:?}"
        );
        assert!(body.next().await.is_none());
    }

    #[tokio::test]
    async fn a_live_stream_keeps_its_session_alive() {
        let stream = StreamState::new();
        assert!(stream.is_live());
        stream.append(json!({"type":"progress"}));
        assert!(stream.is_live());
        stream.finish();
        assert!(!stream.is_live());
    }

    #[tokio::test]
    async fn stream_wakeups_are_not_lost_between_check_and_wait() {
        let stream = StreamState::new();
        let mut wake = stream.subscribe();
        // Producer appends after the reader subscribes but before it waits.
        stream.append(json!({"type":"first"}));
        assert!(matches!(stream.next_after(0), StreamRead::Event(1, _)));
        tokio::time::timeout(std::time::Duration::from_millis(200), wake.changed())
            .await
            .expect("wakeup was dropped")
            .expect("stream wake channel closed");

        // A finished stream wakes every reader, not just one waiter.
        let mut first = stream.subscribe();
        let mut second = stream.subscribe();
        stream.finish();
        for wake in [&mut first, &mut second] {
            tokio::time::timeout(std::time::Duration::from_millis(200), wake.changed())
                .await
                .expect("completion wakeup was dropped")
                .expect("stream wake channel closed");
        }
    }

    #[test]
    fn stream_logs_are_bounded_and_evict_oldest() {
        let stream = StreamState::new();
        for index in 0..(MAX_STREAM_EVENTS + 5) {
            stream.append(json!({"seq": index}));
        }
        assert_eq!(stream.log.lock().unwrap().entries.len(), MAX_STREAM_EVENTS);
        assert!(matches!(stream.next_after(0), StreamRead::Gap));
        assert!(matches!(stream.next_after(5), StreamRead::Event(6, _)));
        let latest = (MAX_STREAM_EVENTS + 5) as u64;
        assert!(
            matches!(stream.next_after(latest - 1), StreamRead::Event(seq, _) if seq == latest)
        );
        assert!(matches!(stream.next_after(latest), StreamRead::Pending));

        stream.finish();
        assert!(matches!(stream.next_after(latest), StreamRead::Finished));
    }

    #[test]
    fn an_exact_budget_event_shares_its_encoded_payload_across_reads() {
        let stream = StreamState::new();
        stream.append(Value::String("x".repeat(MAX_STREAM_BYTES - 2)));
        assert_eq!(stream.log.lock().unwrap().bytes, MAX_STREAM_BYTES);
        let StreamRead::Event(1, first) = stream.next_after(0) else {
            panic!("the event fits exactly");
        };
        let StreamRead::Event(1, second) = stream.next_after(0) else {
            panic!("a second reader should see the same event");
        };
        assert_eq!(first.as_ptr(), second.as_ptr());
        assert_eq!(first.len(), MAX_STREAM_BYTES);

        stream.append(Value::Null);
        assert!(stream.is_gap(0));
        assert!(matches!(stream.next_after(1), StreamRead::Event(2, payload) if payload == "null"));
    }

    #[test]
    fn a_single_oversized_event_does_not_bypass_the_replay_budget() {
        let stream = StreamState::new();
        stream.append(json!({"text":"x".repeat(9 * 1024 * 1024)}));
        let bytes = stream.log.lock().unwrap().bytes;
        assert!(
            bytes <= MAX_STREAM_BYTES,
            "retained {bytes} bytes in one event"
        );
        assert!(
            stream.is_gap(0),
            "resuming before that event must report a gap"
        );
        assert!(!stream.is_gap(1));
        assert!(matches!(stream.next_after(0), StreamRead::Gap));

        stream.append(json!({"text":"next"}));
        assert!(stream.is_gap(0));
        assert!(matches!(stream.next_after(1), StreamRead::Event(2, _)));
    }

    #[test]
    fn stream_registry_keeps_only_the_newest_streams() {
        let mut registry = StreamRegistry::default();
        let mut ids = Vec::new();
        for _ in 0..(MAX_STREAMS + 3) {
            let stream = StreamState::new();
            ids.push(stream.id.clone());
            registry.insert(stream);
        }
        assert_eq!(registry.states.len(), MAX_STREAMS);
        assert!(!registry.states.contains_key(&ids[0]));
        assert!(registry
            .states
            .contains_key(ids.last().expect("last stream")));
    }

    #[test]
    fn token_comparison_is_length_and_prefix_safe() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secre"));
        assert!(!constant_time_eq(b"", b"secret"));
        assert!(constant_time_eq(b"", b""));
    }

    #[tokio::test]
    async fn websocket_closes_instead_of_skipping_lost_responses() {
        use rpi_extcore::host::HostSession;
        use tokio_tungstenite::tungstenite::{protocol::frame::coding::CloseCode, Message};

        let (stdin, _peer) = tokio::io::duplex(4096);
        let (host, _injector) = HostSession::test_connection(stdin, 16);
        let session = HttpSession::spawn(McpServer::from_session(host)).await;
        let route_session = session.clone();
        let app = Router::new().route(
            WS_ENDPOINT,
            get(move |upgrade: WebSocketUpgrade| {
                let session = route_session.clone();
                async move {
                    let (sender, receiver) = broadcast::channel(2);
                    for id in 1..=3 {
                        sender
                            .send(json!({"jsonrpc":"2.0","id":id,"result":{}}))
                            .unwrap();
                    }
                    upgrade.on_upgrade(move |socket| async move {
                        pump(
                            socket,
                            session.id.clone(),
                            session.inbound.clone(),
                            receiver,
                            session,
                        )
                        .await;
                        drop(sender);
                    })
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            let (mut socket, _) =
                tokio_tungstenite::connect_async(format!("ws://{addr}{WS_ENDPOINT}"))
                    .await
                    .unwrap();
            let hello = socket.next().await.unwrap().unwrap();
            assert!(matches!(hello, Message::Text(text) if text.contains("rpi/session")));
            socket.next().await.unwrap().unwrap()
        })
        .await;
        server.abort();
        session.shutdown().await;
        let message = result.expect("websocket did not report the lost frames");
        assert!(
            matches!(&message, Message::Close(Some(close)) if close.code == CloseCode::Error),
            "expected an explicit failure, received {message:?}"
        );
    }

    #[tokio::test]
    async fn non_loopback_binds_require_a_token() {
        let factory: SessionFactory = Arc::new(|| Box::pin(async { Err("unused".to_string()) }));
        let error = serve_with_factory(HttpOptions::new("0.0.0.0:0"), factory)
            .await
            .unwrap_err();
        assert!(error.contains("without --token"), "{error}");
    }

    #[test]
    fn bearer_token_is_required_when_configured() {
        let state = state(Some("secret"), &[]);
        assert!(state
            .check_access(&headers(&[("host", "127.0.0.1:1")]))
            .is_err());
        assert!(state
            .check_access(&headers(&[
                ("host", "127.0.0.1:1"),
                ("authorization", "Bearer secret")
            ]))
            .is_ok());
        assert!(state
            .check_access(&headers(&[
                ("host", "127.0.0.1:1"),
                ("authorization", "Bearer wrong")
            ]))
            .is_err());
    }

    #[test]
    fn cross_origin_requests_are_rejected() {
        let state = state(None, &[]);
        let error = state
            .check_access(&headers(&[
                ("host", "127.0.0.1:1"),
                ("origin", "https://evil.example"),
            ]))
            .unwrap_err();
        assert_eq!(error.0, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn incomplete_json_replies_return_an_explicit_error() {
        let (sender, mut receiver) = broadcast::channel(2);
        sender.send(json!({"id":1,"result":{}})).unwrap();
        let ids = HashSet::from([json!(1), json!(2)]);
        let deadline = Instant::now();
        let (_stop, mut stop) = watch::channel(false);
        let timed_out = gather(&mut receiver, ids, deadline, &mut stop)
            .await
            .unwrap_err();
        assert_eq!(timed_out.0, StatusCode::GATEWAY_TIMEOUT);

        let (sender, mut receiver) = broadcast::channel(2);
        sender.send(json!({"id":1,"result":{}})).unwrap();
        drop(sender);
        let ids = HashSet::from([json!(1), json!(2)]);
        let closed = gather(&mut receiver, ids, deadline, &mut stop)
            .await
            .unwrap_err();
        assert_eq!(closed.0, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn sse_reports_timeout_for_only_the_unanswered_request() {
        let (sender, receiver) = broadcast::channel(2);
        sender.send(json!({"id":1,"result":{}})).unwrap();
        let stream = StreamState::new();
        let ids = HashSet::from([json!(1), json!("unanswered")]);
        let (_stop, stop) = watch::channel(false);
        spawn_stream(
            stream.clone(),
            receiver,
            ids,
            Instant::now(),
            stop,
            std::future::ready(Ok(())),
        );
        let response = stream_response("session", stream, 0, &state(None, &[]), &HeaderMap::new());
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let replies: Vec<Value> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0], json!({"id":1,"result":{}}));
        assert_eq!(replies[1]["id"], "unanswered");
        assert_eq!(replies[1]["error"]["code"], -32603);
    }

    #[tokio::test]
    async fn streamed_post_reports_unanswered_requests_on_session_stop() {
        let (_sender, receiver) = broadcast::channel(2);
        let (shutdown, stop) = watch::channel(false);
        let stream = StreamState::new();
        spawn_stream(
            stream.clone(),
            receiver,
            HashSet::from([json!(7)]),
            Instant::now() + REQUEST_DEADLINE,
            stop,
            std::future::ready(Ok(())),
        );
        shutdown.send_replace(true);
        let response = stream_response("session", stream, 0, &state(None, &[]), &HeaderMap::new());
        let bytes = tokio::time::timeout(
            Duration::from_secs(2),
            axum::body::to_bytes(response.into_body(), 4096),
        )
        .await
        .unwrap()
        .unwrap();
        let data = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap();
        let reply: Value = serde_json::from_str(data).unwrap();
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["error"]["code"], -32603);
        assert_eq!(
            reply["error"]["message"],
            "MCP session closed before all replies arrived"
        );
    }

    #[tokio::test]
    async fn outbound_lag_errors_preserve_request_id_types() {
        let (sender, receiver) = broadcast::channel(1);
        sender.send(json!({"id":1,"result":{}})).unwrap();
        sender.send(json!({"id":2,"result":{}})).unwrap();
        let stream = StreamState::new();
        let ids = HashSet::from([json!(7), json!("7")]);
        let (_stop, stop) = watch::channel(false);
        spawn_stream(
            stream.clone(),
            receiver,
            ids.clone(),
            Instant::now() + REQUEST_DEADLINE,
            stop,
            std::future::ready(Ok(())),
        );

        let response = stream_response("session", stream, 0, &state(None, &[]), &HeaderMap::new());
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let replies: HashSet<Value> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|line| {
                let reply: Value = serde_json::from_str(line).unwrap();
                assert_eq!(reply["error"]["code"], -32603);
                reply["id"].clone()
            })
            .collect();
        assert_eq!(replies, ids);
    }

    #[test]
    fn classifies_bodies_and_streaming_requests() {
        let frames = parse_frames(br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#).unwrap();
        assert!(is_request(&frames[0]));
        assert!(parse_frames(br#"[]"#).is_err());
        assert!(parse_frames(b"not json").is_err());

        let sse = headers(&[("accept", "application/json, text/event-stream")]);
        let prompt = parse_frames(
            br#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rpi_prompt"}}"#,
        )
        .unwrap();
        assert!(wants_stream(&prompt, &sse));
        assert!(!wants_stream(
            &prompt,
            &headers(&[("accept", "application/json")])
        ));

        let list = parse_frames(br#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#).unwrap();
        assert!(!wants_stream(&list, &sse));

        let notification = parse_frames(
            br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#,
        )
        .unwrap();
        assert!(!is_request(&notification[0]));
    }

    #[test]
    fn authority_parsing_handles_ports_userinfo_and_ipv6() {
        assert_eq!(authority_host("http://localhost:5173"), Some("localhost"));
        assert_eq!(
            authority_host("https://user:pw@ide.example:443/x"),
            Some("ide.example")
        );
        assert_eq!(authority_host("[::1]:3030"), Some("::1"));
        assert_eq!(authority_host("127.0.0.1:8080"), Some("127.0.0.1"));
    }
}
