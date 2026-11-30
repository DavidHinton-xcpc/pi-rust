//! Loopback tests for the Streamable HTTP and WebSocket transports.

use rpi_extcore::host::HostSession;
use rpi_mcp_server::http::{serve_listener, serve_listener_until, HttpOptions, SessionFactory};
use rpi_mcp_server::McpServer;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

const TOKEN: &str = "test-token";

/// Native commands the scripted host received, for lifecycle assertions.
type CommandLog = Arc<Mutex<Vec<Value>>>;

/// Factory that records what the server writes to the native child.
fn recording_factory(commands: CommandLog) -> SessionFactory {
    Arc::new(move || {
        let commands = Arc::clone(&commands);
        Box::pin(async move {
            let (host_stdin, host_commands) = tokio::io::duplex(64 * 1024);
            let (session, _events) = HostSession::test_connection_with_ready(
                host_stdin,
                64,
                json!({
                    "type": "ready",
                    "protocol": "rpi",
                    "supportedCommands": ["get_state", "get_messages", "compact"],
                }),
            );
            tokio::spawn(async move {
                use tokio::io::AsyncBufReadExt;
                let mut lines = tokio::io::BufReader::new(host_commands).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Ok(value) = serde_json::from_str::<Value>(&line) {
                        commands.lock().unwrap().push(value);
                    }
                }
            });
            Ok(McpServer::from_session(session))
        })
    })
}

/// Start a loopback listener backed by a scripted native host.
async fn start(token: Option<&str>) -> String {
    let factory = recording_factory(Arc::new(Mutex::new(Vec::new())));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let mut options = HttpOptions::new(address.to_string());
    options.token = token.map(str::to_string);
    tokio::spawn(async move {
        let _ = serve_listener(listener, options, factory).await;
    });
    format!("http://{address}")
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .expect("client")
}

fn initialize_body(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {"protocolVersion": "2025-06-18"},
    })
}

async fn open_session(base: &str) -> String {
    let response = client()
        .post(format!("{base}/mcp"))
        .json(&initialize_body(1))
        .send()
        .await
        .expect("initialize");
    assert_eq!(response.status(), 200);
    response
        .headers()
        .get("mcp-session-id")
        .expect("session id header")
        .to_str()
        .unwrap()
        .to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_cap_and_graceful_shutdown() {
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let factory = recording_factory(Arc::new(Mutex::new(Vec::new())));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let mut options = HttpOptions::new(address.to_string());
    options.max_sessions = 1;
    let serving = tokio::spawn(async move {
        serve_listener_until(listener, options, factory, async move {
            let _ = shutdown_rx.await;
        })
        .await
    });
    let base = format!("http://{address}");

    open_session(&base).await;
    let status = client()
        .post(format!("{base}/mcp"))
        .json(&initialize_body(2))
        .send()
        .await
        .expect("second session")
        .status();
    assert_eq!(status, 429);

    shutdown.send(()).expect("signal shutdown");
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), serving)
        .await
        .expect("shutdown is bounded")
        .expect("listener task");
    assert!(result.is_ok(), "{result:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_a_session_ends_pending_post_and_live_readers() {
    use futures_util::StreamExt;
    use std::time::Duration;

    let commands = Arc::new(Mutex::new(Vec::new()));
    let factory = recording_factory(Arc::clone(&commands));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        serve_listener(listener, HttpOptions::new(address.to_string()), factory).await
    });

    let session = open_session(&format!("http://{address}")).await;
    let url = format!("http://{address}/mcp");
    let mut get = client()
        .get(&url)
        .header("mcp-session-id", &session)
        .header("accept", "text/event-stream")
        .send()
        .await
        .unwrap()
        .bytes_stream();
    let (mut socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{address}/mcp/ws?session={session}"))
            .await
            .unwrap();
    assert!(socket.next().await.unwrap().unwrap().is_text());

    let post = tokio::spawn(
        client()
            .post(&url)
            .header("mcp-session-id", &session)
            .json(
                &json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                    "name":"rpi_prompt","arguments":{"message":"no settlement"}
                }}),
            )
            .send(),
    );
    tokio::time::timeout(Duration::from_secs(3), async {
        while !commands
            .lock()
            .unwrap()
            .iter()
            .any(|cmd| cmd["type"] == "prompt")
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let deleted = client()
        .delete(&url)
        .header("mcp-session-id", &session)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 204);
    let failed = tokio::time::timeout(Duration::from_secs(2), post)
        .await
        .expect("DELETE must wake a pending JSON POST")
        .unwrap()
        .unwrap();
    assert_eq!(failed.status(), 503);
    assert!(tokio::time::timeout(Duration::from_secs(2), get.next())
        .await
        .expect("DELETE must end standalone SSE")
        .is_none());
    let terminal = tokio::time::timeout(Duration::from_secs(2), socket.next())
        .await
        .expect("DELETE must end the private WebSocket");
    assert!(match terminal {
        None | Some(Err(_)) => true,
        Some(Ok(frame)) => frame.is_close(),
    });
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_initializes_cannot_exceed_the_session_cap() {
    let factory: SessionFactory = Arc::new(|| {
        Box::pin(async {
            // Slow spawn widens the window a naive count-then-create would leak.
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            let (host_stdin, _) = tokio::io::duplex(64 * 1024);
            let (session, _events) = HostSession::test_connection_with_ready(
                host_stdin,
                64,
                json!({"type":"ready","protocol":"rpi","supportedCommands":["get_state"]}),
            );
            Ok(McpServer::from_session(session))
        })
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let mut options = HttpOptions::new(address.to_string());
    options.max_sessions = 1;
    tokio::spawn(async move {
        let _ = serve_listener(listener, options, factory).await;
    });
    let base = format!("http://{address}");

    let mut tasks = Vec::new();
    for id in 1..=3 {
        let url = format!("{base}/mcp");
        tasks.push(tokio::spawn(async move {
            client()
                .post(url)
                .json(&initialize_body(id))
                .send()
                .await
                .expect("initialize")
                .status()
                .as_u16()
        }));
    }
    let mut statuses = Vec::new();
    for task in tasks {
        statuses.push(task.await.expect("join"));
    }
    assert_eq!(
        statuses.iter().filter(|status| **status == 200).count(),
        1,
        "{statuses:?}"
    );
    assert_eq!(
        statuses.iter().filter(|status| **status == 429).count(),
        2,
        "{statuses:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinitializing_an_existing_session_is_rejected() {
    let base = start(None).await;
    let session = open_session(&base).await;
    let response = client()
        .post(format!("{base}/mcp"))
        .header("mcp-session-id", &session)
        .json(&initialize_body(2))
        .send()
        .await
        .expect("re-initialize");
    assert_eq!(response.status(), 400);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cors_preflight_only_allows_known_origins() {
    let base = start(None).await;
    let local = client()
        .request(reqwest::Method::OPTIONS, format!("{base}/mcp"))
        .header("origin", "http://localhost:5173")
        .header("access-control-request-method", "POST")
        .send()
        .await
        .expect("preflight");
    assert_eq!(local.status(), 204);
    assert_eq!(
        local
            .headers()
            .get("access-control-allow-origin")
            .unwrap()
            .to_str()
            .unwrap(),
        "http://localhost:5173"
    );
    assert!(local
        .headers()
        .get("access-control-expose-headers")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("mcp-session-id"));
    assert!(local
        .headers()
        .get("access-control-allow-headers")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("last-event-id"));

    let foreign = client()
        .request(reqwest::Method::OPTIONS, format!("{base}/mcp"))
        .header("origin", "https://evil.example")
        .send()
        .await
        .expect("preflight");
    assert_eq!(foreign.status(), 403);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancellation_reaches_the_native_host() {
    let commands: CommandLog = Arc::new(Mutex::new(Vec::new()));
    let factory = recording_factory(Arc::clone(&commands));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    tokio::spawn(async move {
        let _ = serve_listener(listener, HttpOptions::new(address.to_string()), factory).await;
    });
    let base = format!("http://{address}");
    let session = open_session(&base).await;

    // The prompt never settles: this checks the cancellation path, not a run.
    let prompt = {
        let base = base.clone();
        let session = session.clone();
        tokio::spawn(async move {
            let _ = client()
                .post(format!("{base}/mcp"))
                .header("mcp-session-id", &session)
                .json(&json!({
                    "jsonrpc":"2.0",
                    "id":2,
                    "method":"tools/call",
                    "params":{"name":"rpi_prompt","arguments":{"message":"long run"}},
                }))
                .send()
                .await;
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let status = client()
        .post(format!("{base}/mcp"))
        .header("mcp-session-id", &session)
        .json(&json!({
            "jsonrpc":"2.0",
            "method":"notifications/cancelled",
            "params":{"requestId":2,"reason":"test"},
        }))
        .send()
        .await
        .expect("cancel")
        .status();
    assert_eq!(status, 202);

    let mut aborted = false;
    for _ in 0..40 {
        if commands
            .lock()
            .unwrap()
            .iter()
            .any(|command| command["type"] == "abort")
        {
            aborted = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(aborted, "{commands:#?}");
    prompt.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn creates_a_session_and_routes_requests() {
    let base = start(None).await;
    let session = open_session(&base).await;

    let body: Value = client()
        .post(format!("{base}/mcp"))
        .header("mcp-session-id", &session)
        .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
        .send()
        .await
        .expect("tools/list")
        .json()
        .await
        .expect("json body");
    assert_eq!(body["id"], 2);
    assert_eq!(body["result"]["tools"].as_array().unwrap().len(), 8);

    // Without a session id there is no native session to route to.
    let status = client()
        .post(format!("{base}/mcp"))
        .json(&json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}))
        .send()
        .await
        .expect("missing session")
        .status();
    assert_eq!(status, 400);

    // Unknown sessions expire into 404, per the Streamable HTTP contract.
    let status = client()
        .post(format!("{base}/mcp"))
        .header("mcp-session-id", "does-not-exist")
        .json(&json!({"jsonrpc":"2.0","id":4,"method":"tools/list"}))
        .send()
        .await
        .expect("unknown session")
        .status();
    assert_eq!(status, 404);
}

#[tokio::test]
async fn large_post_batch_collects_replies_while_dispatching_requests() {
    let base = start(None).await;
    let sid = open_session(&base).await;
    let batch: Vec<Value> = (1..=512)
        .map(|id| json!({"jsonrpc":"2.0","id":id,"method":"ping"}))
        .collect();
    let response = client()
        .post(format!("{base}/mcp"))
        .header("mcp-session-id", sid)
        .json(&batch)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(status, 200, "{body}");
    let replies: Vec<Value> = serde_json::from_str(&body).unwrap();
    assert_eq!(replies.len(), batch.len());
    let mut ids: Vec<u64> = replies
        .iter()
        .map(|reply| {
            assert_eq!(reply["result"], json!({}));
            reply["id"].as_u64().unwrap()
        })
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, (1..=512).collect::<Vec<_>>());
}

#[tokio::test]
async fn batch_replies_preserve_numeric_and_string_ids() {
    let base = start(None).await;
    let sid = open_session(&base).await;
    let response = client()
        .post(format!("{base}/mcp"))
        .header("mcp-session-id", sid)
        .json(&json!([
            {"jsonrpc":"2.0","id":7,"method":"ping"},
            {"jsonrpc":"2.0","id":"7","method":"ping"}
        ]))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    let replies = body
        .as_array()
        .unwrap_or_else(|| panic!("missing batch replies: {body}"));
    assert_eq!(replies.len(), 2);
    for id in [json!(7), json!("7")] {
        assert!(replies
            .iter()
            .any(|reply| reply["id"] == id && reply["result"].is_object()));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notifications_are_accepted_without_a_body() {
    let base = start(None).await;
    let session = open_session(&base).await;
    let response = client()
        .post(format!("{base}/mcp"))
        .header("mcp-session-id", &session)
        .json(&json!({
            "jsonrpc":"2.0",
            "method":"notifications/cancelled",
            "params":{"requestId":99,"reason":"test"},
        }))
        .send()
        .await
        .expect("notification");
    assert_eq!(response.status(), 202);
    assert!(response.bytes().await.expect("body").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_retires_the_session_and_standalone_stream() {
    let base = start(None).await;
    let session = open_session(&base).await;

    // The standalone stream needs a session; without one it is a client error.
    let status = client()
        .get(format!("{base}/mcp"))
        .send()
        .await
        .expect("get without session")
        .status();
    assert_eq!(status, 400);

    let status = client()
        .get(format!("{base}/mcp"))
        .header("mcp-session-id", "nope")
        .send()
        .await
        .expect("get unknown session")
        .status();
    assert_eq!(status, 404);

    let streamed = client()
        .get(format!("{base}/mcp"))
        .header("mcp-session-id", &session)
        .header("accept", "text/event-stream")
        .send()
        .await
        .expect("get");
    assert_eq!(streamed.status(), 200);
    assert_eq!(
        streamed
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap(),
        "text/event-stream"
    );
    drop(streamed);

    let status = client()
        .delete(format!("{base}/mcp"))
        .header("mcp-session-id", &session)
        .send()
        .await
        .expect("delete")
        .status();
    assert_eq!(status, 204);

    let status = client()
        .get(format!("{base}/mcp"))
        .header("mcp-session-id", &session)
        .send()
        .await
        .expect("get after delete")
        .status();
    assert_eq!(status, 404);

    let status = client()
        .post(format!("{base}/mcp"))
        .header("mcp-session-id", &session)
        .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
        .send()
        .await
        .expect("after delete")
        .status();
    assert_eq!(status, 404);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enforces_token_origin_and_protocol_version() {
    let base = start(Some(TOKEN)).await;

    let status = client()
        .post(format!("{base}/mcp"))
        .json(&initialize_body(1))
        .send()
        .await
        .expect("no token")
        .status();
    assert_eq!(status, 401);

    let response = client()
        .post(format!("{base}/mcp"))
        .header("authorization", format!("Bearer {TOKEN}"))
        .json(&initialize_body(2))
        .send()
        .await
        .expect("token");
    assert_eq!(response.status(), 200);
    let session = response
        .headers()
        .get("mcp-session-id")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let status = client()
        .post(format!("{base}/mcp"))
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("origin", "https://evil.example")
        .json(&json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}))
        .send()
        .await
        .expect("bad origin")
        .status();
    assert_eq!(status, 403);

    let status = client()
        .post(format!("{base}/mcp"))
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("mcp-session-id", &session)
        .header("mcp-protocol-version", "1999-01-01")
        .json(&json!({"jsonrpc":"2.0","id":4,"method":"tools/list"}))
        .send()
        .await
        .expect("bad version")
        .status();
    assert_eq!(status, 400);

    let body: Value = client()
        .post(format!("{base}/mcp"))
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("mcp-session-id", &session)
        .header("mcp-protocol-version", "2025-06-18")
        .header("origin", "http://localhost:5173")
        .json(&json!({"jsonrpc":"2.0","id":5,"method":"tools/list"}))
        .send()
        .await
        .expect("allowed")
        .json()
        .await
        .expect("json body");
    assert_eq!(body["id"], 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_preserves_numeric_and_string_response_ids_in_the_same_batch() {
    let base = start(None).await;
    let session = open_session(&base).await;
    let response: Value = client()
        .post(format!("{base}/mcp"))
        .header("mcp-session-id", session)
        .json(&json!([
            {"jsonrpc":"2.0","id":2,"method":"ping"},
            {"jsonrpc":"2.0","id":"2","method":"ping"}
        ]))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let replies = response.as_array().unwrap();
    assert_eq!(replies.len(), 2);
    assert!(replies.iter().any(|reply| reply["id"] == json!(2)));
    assert!(replies.iter().any(|reply| reply["id"] == json!("2")));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_calls_stream_over_sse_when_the_client_accepts_it() {
    let base = start(None).await;
    let session = open_session(&base).await;
    let response = client()
        .post(format!("{base}/mcp"))
        .header("mcp-session-id", &session)
        .header("accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc":"2.0",
            "id":2,
            "method":"tools/call",
            "params":{"name":"rpi_prompt","arguments":{"message":"hi"}},
        }))
        .send()
        .await
        .expect("prompt");
    assert_eq!(response.status(), 200);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap(),
        "text/event-stream"
    );
    // The scripted host never settles this prompt, so the stream stays open:
    // receiving SSE headers already proves the streaming path is taken.
}

mod websocket {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    /// Build the socket URL from the HTTP base plus an explicit path/query.
    async fn connect(
        base: &str,
        suffix: &str,
    ) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>
    {
        let url = format!("ws://{}{suffix}", base.trim_start_matches("http://"));
        let (socket, _) = tokio_tungstenite::connect_async(url)
            .await
            .expect("websocket upgrade");
        socket
    }

    async fn next_json(
        socket: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    ) -> Value {
        loop {
            let message = tokio::time::timeout(std::time::Duration::from_secs(10), socket.next())
                .await
                .expect("frame timeout")
                .expect("socket closed")
                .expect("frame");
            match message {
                Message::Text(text) => {
                    return serde_json::from_str(&text).expect("json frame");
                }
                Message::Close(_) => panic!("closed before a frame arrived"),
                _ => continue,
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn serves_the_same_session_over_a_websocket() {
        let base = start(None).await;
        let mut socket = connect(&base, "/mcp/ws").await;

        // The first frame announces the private session handle.
        let hello = next_json(&mut socket).await;
        assert_eq!(hello["method"], "rpi/session");
        let session = hello["params"]["sessionId"].as_str().unwrap().to_string();

        socket
            .send(Message::Text(initialize_body(1).to_string().into()))
            .await
            .expect("initialize");
        let response = next_json(&mut socket).await;
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"]["protocolVersion"], "2025-06-18");

        socket
            .send(Message::Text(
                json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("tools/list");
        let response = next_json(&mut socket).await;
        assert_eq!(response["id"], 2);
        assert_eq!(response["result"]["tools"].as_array().unwrap().len(), 8);

        // A second socket can reattach to the same native session.
        let mut second = connect(&base, &format!("/mcp/ws?session={session}")).await;
        let hello = next_json(&mut second).await;
        assert_eq!(hello["params"]["sessionId"], session);
        second
            .send(Message::Text(
                json!({"jsonrpc":"2.0","id":3,"method":"tools/list"})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("tools/list on the reattached socket");
        let response = next_json(&mut second).await;
        assert_eq!(response["id"], 3);

        socket
            .send(Message::Text(
                json!({"jsonrpc":"2.0","id":4,"method":"ping"})
                    .to_string()
                    .into(),
            ))
            .await
            .expect("ping on the original socket");
        // A response to the second socket must not precede this ping reply.
        assert_eq!(next_json(&mut socket).await["id"], 4);

        let _ = socket.close(None).await;
        let _ = second.close(None).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rejects_unknown_sessions_and_bad_tokens() {
        let base = start(Some(TOKEN)).await;
        let url = format!(
            "{}/mcp/ws?session=nope",
            base.replacen("http://", "ws://", 1)
        );
        // Unknown session: the upgrade is refused before any frame is served.
        assert!(tokio_tungstenite::connect_async(url).await.is_err());

        let base = start(None).await;
        let url = format!(
            "{}/mcp/ws?session=nope",
            base.replacen("http://", "ws://", 1)
        );
        assert!(tokio_tungstenite::connect_async(url).await.is_err());
    }
}

/// Factory whose scripted host streams a few deltas, settles a prompt, and
/// records every native command it receives.
fn settling_factory_logged(commands: CommandLog) -> SessionFactory {
    Arc::new(move || {
        let commands = Arc::clone(&commands);
        Box::pin(async {
            let (host_stdin, host_commands) = tokio::io::duplex(64 * 1024);
            let (session, events) = HostSession::test_connection_with_ready(
                host_stdin,
                64,
                json!({
                    "type": "ready",
                    "protocol": "rpi",
                    "supportedCommands": ["get_state", "get_messages"],
                }),
            );
            tokio::spawn(async move {
                use tokio::io::AsyncBufReadExt;
                let mut lines = tokio::io::BufReader::new(host_commands).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(command) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    commands.lock().unwrap().push(command.clone());
                    if command["type"] != "prompt" {
                        continue;
                    }
                    let _ = events.send(json!({
                        "type": "response",
                        "id": command["id"],
                        "success": true,
                        "data": {"accepted": true},
                    }));
                    for chunk in ["one ", "two ", "three"] {
                        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                        let _ = events.send(json!({
                            "type": "message_update",
                            "eventType": "text_delta",
                            "delta": chunk,
                        }));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                    events
                        .send_projected(json!({
                            "type": "agent_settled",
                            "outcome": "completed",
                            "finalText": "one two three",
                        }))
                        .await;
                }
            });
            Ok(McpServer::from_session(session))
        })
    })
}

mod resumption {
    use super::*;
    use futures_util::StreamExt;

    struct Sse {
        url: String,
        session: String,
    }

    async fn start() -> Sse {
        start_logged(Arc::new(Mutex::new(Vec::new()))).await
    }

    async fn start_logged(commands: CommandLog) -> Sse {
        let factory = settling_factory_logged(commands);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            let _ = serve_listener(listener, HttpOptions::new(address.to_string()), factory).await;
        });
        let base = format!("http://{address}");
        let session = open_session(&base).await;
        Sse {
            url: format!("{base}/mcp"),
            session,
        }
    }

    /// Parse one SSE chunk batch into `(id, payload)` pairs.
    fn parse(buf: &mut String) -> Vec<(String, Value)> {
        let mut events = Vec::new();
        while let Some(end) = buf.find("\n\n") {
            let block: String = buf.drain(..end + 2).collect();
            let mut id = None;
            let mut data = None;
            for line in block.lines() {
                if let Some(value) = line.strip_prefix("id: ") {
                    id = Some(value.to_string());
                } else if let Some(value) = line.strip_prefix("data: ") {
                    data = Some(value.to_string());
                }
            }
            if let (Some(id), Some(data)) = (id, data) {
                if let Ok(value) = serde_json::from_str::<Value>(&data) {
                    events.push((id, value));
                }
            }
        }
        events
    }

    async fn prompt_request(sse: &Sse, extra: Option<(&str, &str)>) -> reqwest::Response {
        let mut request = client()
            .post(&sse.url)
            .header("mcp-session-id", &sse.session)
            .header("accept", "application/json, text/event-stream");
        if let Some((name, value)) = extra {
            request = request.header(name, value);
        }
        request
            .json(&json!({
                "jsonrpc":"2.0",
                "id":2,
                "method":"tools/call",
                "params":{
                    "name":"rpi_prompt",
                    "arguments":{"message":"hi"},
                    "_meta":{"progressToken":"p1"},
                },
            }))
            .send()
            .await
            .expect("prompt")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn get_resumes_the_original_post_stream() {
        let commands = Arc::new(Mutex::new(Vec::new()));
        let sse = start_logged(Arc::clone(&commands)).await;
        let response = prompt_request(&sse, None).await;
        assert_eq!(response.status(), 200);
        let mut first_body = response.text().await.unwrap();
        let first = parse(&mut first_body);
        let (cursor, _) = first.first().expect("progress precedes the final reply");

        let replay = client()
            .get(&sse.url)
            .header("accept", "text/event-stream")
            .header("mcp-session-id", &sse.session)
            .header("last-event-id", cursor)
            .send()
            .await
            .unwrap();
        assert_eq!(replay.status(), 200);
        let mut replay_body =
            tokio::time::timeout(std::time::Duration::from_secs(2), replay.text())
                .await
                .expect("resumed POST stream must end after its terminal reply")
                .unwrap();
        assert_eq!(parse(&mut replay_body), first[1..]);
        assert_eq!(
            commands
                .lock()
                .unwrap()
                .iter()
                .filter(|cmd| cmd["type"] == "prompt")
                .count(),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn malformed_resume_cursor_cannot_dispatch_a_prompt() {
        let commands = Arc::new(Mutex::new(Vec::new()));
        let sse = start_logged(Arc::clone(&commands)).await;
        let response = prompt_request(&sse, Some(("last-event-id", "malformed"))).await;
        let status = response.status();
        let _ = response.bytes().await.unwrap();
        let count = commands
            .lock()
            .unwrap()
            .iter()
            .filter(|cmd| cmd["type"] == "prompt")
            .count();
        assert_eq!((status.as_u16(), count), (400, 0));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cursor_after_the_latest_event_is_unknown() {
        let sse = start().await;
        let response = prompt_request(&sse, None).await;
        assert_eq!(response.status(), 200);
        let mut body = response.text().await.unwrap();
        let events = parse(&mut body);
        let (first, _) = events.first().expect("a replayable event");
        let (stream_id, _) = first.rsplit_once(':').unwrap();
        let future = format!("{stream_id}:{}", u64::MAX);
        let replay = prompt_request(&sse, Some(("last-event-id", &future))).await;
        assert_eq!(replay.status(), 404);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn valid_resume_uses_the_cursor_without_interpreting_the_body() {
        let commands = Arc::new(Mutex::new(Vec::new()));
        let sse = start_logged(Arc::clone(&commands)).await;
        let response = prompt_request(&sse, None).await;
        assert_eq!(response.status(), 200);
        let mut initial_body = response.text().await.unwrap();
        let initial = parse(&mut initial_body);
        let (first_id, _) = initial.first().expect("a replayable progress event");

        let replay = client()
            .post(&sse.url)
            .header("mcp-session-id", &sse.session)
            .header("last-event-id", first_id)
            .body("this body would not parse as a request")
            .send()
            .await
            .unwrap();
        assert_eq!(replay.status(), 200);
        assert_eq!(replay.headers()["content-type"], "text/event-stream");
        let mut replay_body = replay.text().await.unwrap();
        assert_eq!(parse(&mut replay_body), initial[1..]);
        assert_eq!(
            commands
                .lock()
                .unwrap()
                .iter()
                .filter(|cmd| cmd["type"] == "prompt")
                .count(),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn large_streaming_batch_drains_replies_before_dispatch_finishes() {
        let sse = start().await;
        let mut batch: Vec<Value> = (1..=400)
            .map(|id| json!({"jsonrpc":"2.0","id":id,"method":"ping"}))
            .collect();
        batch.push(
            json!({"jsonrpc":"2.0","id":401,"method":"tools/call","params":{
                "name":"rpi_prompt","arguments":{"message":"hi"}
            }}),
        );
        let response = client()
            .post(&sse.url)
            .header("mcp-session-id", &sse.session)
            .header("accept", "application/json, text/event-stream")
            .json(&batch)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let mut body = response.text().await.unwrap();
        let replies = parse(&mut body);
        assert_eq!(replies.len(), batch.len());
        let mut ids: Vec<u64> = replies
            .iter()
            .map(|(_, reply)| {
                assert!(reply["result"].is_object(), "{reply}");
                reply["id"].as_u64().unwrap()
            })
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, (1..=401).collect::<Vec<_>>());
        let terminal = replies
            .iter()
            .find(|(_, reply)| reply["id"] == 401)
            .unwrap();
        assert_eq!(terminal.1["result"]["isError"], false);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resumes_an_interrupted_stream_from_last_event_id() {
        let commands: CommandLog = Arc::new(Mutex::new(Vec::new()));
        let sse = start_logged(Arc::clone(&commands)).await;
        let response = prompt_request(&sse, None).await;
        assert_eq!(response.status(), 200);

        // Read the first event, then drop the connection mid-stream.
        let mut stream = response.bytes_stream();
        let mut buffer = String::new();
        let mut first: Vec<(String, Value)> = Vec::new();
        while first.is_empty() {
            let chunk = tokio::time::timeout(std::time::Duration::from_secs(10), stream.next())
                .await
                .expect("first event")
                .expect("chunk")
                .expect("body");
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            first = parse(&mut buffer);
        }
        drop(stream);
        let (last_id, _) = first.first().expect("first event").clone();
        assert!(last_id.contains(':'), "{last_id}");

        // Let the producer finish while no client is attached.
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;

        let resumed = prompt_request(&sse, Some(("last-event-id", &last_id))).await;
        assert_eq!(resumed.status(), 200);
        let mut stream = resumed.bytes_stream();
        let mut buffer = String::new();
        let mut replay: Vec<(String, Value)> = Vec::new();
        loop {
            let chunk =
                match tokio::time::timeout(std::time::Duration::from_secs(10), stream.next()).await
                {
                    Ok(Some(Ok(chunk))) => chunk,
                    Ok(Some(Err(error))) => panic!("stream error: {error}"),
                    Ok(None) | Err(_) => break,
                };
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            replay.extend(parse(&mut buffer));
        }
        assert!(!replay.is_empty(), "resumed stream replayed nothing");
        // Every replayed event comes after the acknowledged one.
        let acknowledged: u64 = last_id.rsplit_once(':').unwrap().1.parse().unwrap();
        for (id, _) in &replay {
            let seq: u64 = id.rsplit_once(':').unwrap().1.parse().unwrap();
            assert!(seq > acknowledged, "{id} <= {last_id}");
        }
        let final_event = replay.last().expect("final event").1.clone();
        assert_eq!(final_event["id"], 2, "{final_event:#?}");
        assert_eq!(final_event["result"]["isError"], false, "{final_event:#?}");

        // The resumed POST replays the stream; it must never start a second run.
        // Give a wrongly forwarded body time to reach the native host first.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let prompts = commands
            .lock()
            .unwrap()
            .iter()
            .filter(|command| command["type"] == "prompt")
            .count();
        assert_eq!(prompts, 1, "resume re-executed the prompt");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_oversized_reply_ends_sse_and_expires_earlier_cursors() {
        let commands = Arc::new(Mutex::new(Vec::new()));
        let sse = start_logged(Arc::clone(&commands)).await;
        let response = client()
            .post(&sse.url)
            .header("mcp-session-id", &sse.session)
            .header("accept", "application/json, text/event-stream")
            .json(&json!({
                "jsonrpc":"2.0",
                "id":"x".repeat(9 * 1024 * 1024),
                "method":"tools/call",
                "params":{
                    "name":"rpi_prompt",
                    "arguments":{"message":"hi"},
                    "_meta":{"progressToken":"p1"},
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);

        let mut body = response.bytes_stream();
        let mut buffer = String::new();
        let mut last_id = None;
        let mut disconnected = false;
        while let Some(chunk) = body.next().await {
            match chunk {
                Ok(chunk) => {
                    buffer.push_str(std::str::from_utf8(&chunk).unwrap());
                    for (id, event) in parse(&mut buffer) {
                        assert_eq!(event["method"], "notifications/progress");
                        last_id = Some(id);
                    }
                }
                Err(_) => {
                    disconnected = true;
                    break;
                }
            }
        }
        assert!(
            disconnected,
            "oversized SSE reply must produce a body error"
        );
        let last_id = last_id.expect("progress before the reply was visible");
        assert_eq!(
            prompt_request(&sse, Some(("last-event-id", &last_id)))
                .await
                .status(),
            404
        );
        assert_eq!(
            commands
                .lock()
                .unwrap()
                .iter()
                .filter(|value| value["type"] == "prompt")
                .count(),
            1,
            "resuming after a discarded reply must not rerun the prompt"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_streaming_prompts_progress_is_not_copied_to_standalone_get() {
        let sse = start().await;
        let subscribed = client()
            .post(&sse.url)
            .header("mcp-session-id", &sse.session)
            .json(
                &json!({"jsonrpc":"2.0","id":50,"method":"resources/subscribe","params":{
                    "uri":"rpi://session/transcript"
                }}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(subscribed.status(), 200);

        let independent = client()
            .get(&sse.url)
            .header("accept", "text/event-stream")
            .header("mcp-session-id", &sse.session)
            .send()
            .await
            .unwrap();
        assert_eq!(independent.status(), 200);
        let response = prompt_request(&sse, None).await;
        assert_eq!(response.status(), 200);
        let mut post_body = response.text().await.unwrap();
        let post_frames = parse(&mut post_body);
        assert!(post_frames
            .iter()
            .any(|(_, frame)| { frame["method"] == "notifications/progress" }));
        let mut independent_body = independent.bytes_stream();
        let mut buffer = String::new();
        let mut methods = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let bytes = independent_body.next().await.unwrap().unwrap();
                buffer.push_str(std::str::from_utf8(&bytes).unwrap());
                for (_, frame) in parse(&mut buffer) {
                    let method = frame["method"].as_str().unwrap().to_owned();
                    methods.push(method);
                }
                if methods
                    .iter()
                    .any(|method| method == "notifications/resources/updated")
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(methods, ["notifications/resources/updated"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_last_event_id_is_rejected() {
        let sse = start().await;
        let response = prompt_request(&sse, Some(("last-event-id", "deadbeef:1"))).await;
        assert_eq!(response.status(), 404);
    }
}

/// The standalone `GET /mcp` stream carries server notifications, and its events
/// can be replayed from `Last-Event-ID`.
mod standalone_stream {
    use super::*;
    use futures_util::StreamExt;

    fn parse(buf: &mut String) -> Vec<(String, Value)> {
        let mut events = Vec::new();
        while let Some(end) = buf.find("\n\n") {
            let block: String = buf.drain(..end + 2).collect();
            let mut id = None;
            let mut data = None;
            for line in block.lines() {
                if let Some(value) = line.strip_prefix("id: ") {
                    id = Some(value.to_string());
                } else if let Some(value) = line.strip_prefix("data: ") {
                    data = Some(value.to_string());
                }
            }
            if let (Some(id), Some(data)) = (id, data) {
                if let Ok(value) = serde_json::from_str::<Value>(&data) {
                    events.push((id, value));
                }
            }
        }
        events
    }

    /// Read SSE frames until `predicate` matches, or the deadline passes.
    async fn read_until(
        response: reqwest::Response,
        mut predicate: impl FnMut(&Value) -> bool,
    ) -> Option<(String, Value)> {
        let mut stream = response.bytes_stream();
        let mut buffer = String::new();
        loop {
            let chunk =
                match tokio::time::timeout(std::time::Duration::from_secs(10), stream.next()).await
                {
                    Ok(Some(Ok(chunk))) => chunk,
                    Ok(Some(Err(error))) => panic!("stream error: {error}"),
                    Ok(None) | Err(_) => return None,
                };
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            for (id, value) in parse(&mut buffer) {
                if predicate(&value) {
                    return Some((id, value));
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delivers_resource_updates_and_replays_them() {
        let factory = settling_factory_logged(Arc::new(Mutex::new(Vec::new())));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            let _ = serve_listener(listener, HttpOptions::new(address.to_string()), factory).await;
        });
        let base = format!("http://{address}");
        let session = open_session(&base).await;

        let status = client()
            .post(format!("{base}/mcp"))
            .header("mcp-session-id", &session)
            .json(&json!({
                "jsonrpc":"2.0","id":2,"method":"resources/subscribe",
                "params":{"uri":"rpi://session/transcript"},
            }))
            .send()
            .await
            .expect("subscribe")
            .status();
        assert_eq!(status, 200);

        // Settle a run while the standalone stream is not open yet, so the
        // notification has to be retained for the GET below.
        let prompt = {
            let base = base.clone();
            let session = session.clone();
            tokio::spawn(async move {
                let _ = client()
                    .post(format!("{base}/mcp"))
                    .header("mcp-session-id", &session)
                    .json(&json!({
                        "jsonrpc":"2.0","id":3,"method":"tools/call",
                        "params":{"name":"rpi_prompt","arguments":{"message":"hi"}},
                    }))
                    .send()
                    .await;
            })
        };

        let response = client()
            .get(format!("{base}/mcp"))
            .header("mcp-session-id", &session)
            .header("accept", "text/event-stream")
            .send()
            .await
            .expect("get");
        let update = read_until(response, |value| {
            value["method"] == "notifications/resources/updated"
        })
        .await
        .expect("resource update on the standalone stream");
        assert_eq!(update.1["params"]["uri"], "rpi://session/transcript");
        let (stream_id, seq) = update.0.rsplit_once(':').unwrap();
        let seq: u64 = seq.parse().unwrap();
        assert!(seq >= 1, "{update:?}");
        prompt.abort();

        // Replaying from an earlier id returns the same notification.
        let replay = client()
            .get(format!("{base}/mcp"))
            .header("mcp-session-id", &session)
            .header("accept", "text/event-stream")
            .header("last-event-id", format!("{stream_id}:0"))
            .send()
            .await
            .expect("replay");
        let replayed = read_until(replay, |value| {
            value["method"] == "notifications/resources/updated"
        })
        .await
        .expect("replayed update");
        assert_eq!(replayed.0, update.0);

        // A foreign cursor must not replay the standalone notification log.
        let foreign = client()
            .get(format!("{base}/mcp"))
            .header("mcp-session-id", &session)
            .header("accept", "text/event-stream")
            .header("last-event-id", "some-other-stream:99")
            .send()
            .await
            .expect("foreign id");
        assert_eq!(foreign.status(), 404);

        let malformed = client()
            .get(format!("{base}/mcp"))
            .header("mcp-session-id", &session)
            .header("accept", "text/event-stream")
            .header("last-event-id", "malformed")
            .send()
            .await
            .unwrap();
        assert_eq!(malformed.status(), 400);
    }
}
