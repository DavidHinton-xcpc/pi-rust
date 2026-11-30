//! Dispatcher tests against a scripted native host (no real `rpi` process).
//!
//! These cover framing, method routing, tool validation and native request
//! correlation. They are not a substitute for the provenance-gated smoke run
//! against a real binary.

use rpi_extcore::host::{HostSession, TestEvents};
use rpi_mcp_server::{serve, McpServer};
use rpi_plugin_sdk::stdio::InputLine;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader, DuplexStream};
use tokio::sync::watch;

struct Harness {
    server: Arc<McpServer>,
    events: TestEvents,
    stdin: VecDeque<String>,
    downstream: DuplexStream,
    /// Native events to inject after a delay, in milliseconds.
    injections: Vec<(u64, Value)>,
}

impl Harness {
    fn new() -> Self {
        // The host's stdin is the server's downstream command stream.
        let (host_stdin, downstream) = tokio::io::duplex(256 * 1024);
        // Advertise the commands the adapter gates on, like a real host would.
        let (session, events) = HostSession::test_connection_with_ready(
            host_stdin,
            64,
            json!({
                "type": "ready",
                "protocol": "rpi",
                "supportedCommands": [
                    "get_state",
                    "get_messages",
                    "compact",
                    "get_available_models",
                    "get_available_thinking_levels",
                    "set_model",
                    "set_thinking_level",
                    "abort",
                ],
            }),
        );
        Self {
            server: Arc::new(McpServer::from_session(session)),
            events,
            stdin: VecDeque::new(),
            downstream,
            injections: Vec::new(),
        }
    }

    fn push(&mut self, value: Value) {
        self.stdin.push_back(value.to_string());
    }

    /// Inject a native event once the dispatcher has started.
    fn inject(&mut self, delay_ms: u64, event: Value) {
        self.injections.push((delay_ms, event));
    }

    /// Run the dispatcher, feed queued frames, then stop it and return every
    /// frame the server wrote. `reply` answers native commands.
    async fn run<S>(self, reply: S) -> (Vec<Value>, Vec<Value>)
    where
        S: Fn(&Value) -> Option<Value> + Send + 'static,
    {
        self.run_with_elicitation(reply, |frame| {
            Some(json!({
                "jsonrpc": "2.0",
                "id": frame["id"],
                "result": {"action": "accept", "content": {"choice": "Allow"}},
            }))
        })
        .await
    }

    async fn run_with_elicitation<S>(
        mut self,
        reply: S,
        mut on_elicitation: impl FnMut(&Value) -> Option<Value>,
    ) -> (Vec<Value>, Vec<Value>)
    where
        S: Fn(&Value) -> Option<Value> + Send + 'static,
    {
        let input = Arc::new(Mutex::new(std::mem::take(&mut self.stdin)));
        let replies = Arc::clone(&input);
        let poll = {
            let input = Arc::clone(&input);
            move || {
                Ok(match input.lock().unwrap().pop_front() {
                    Some(line) => InputLine::Line(line),
                    None => InputLine::Pending,
                })
            }
        };
        let (out, out_reader) = tokio::io::duplex(256 * 1024);
        let (stop_tx, stop_rx) = watch::channel(false);
        let events = self.events.clone();
        let commands_seen = Arc::new(Mutex::new(Vec::new()));
        let commands_handle = Arc::clone(&commands_seen);
        // Native command pump: answer like `rpi --mode rpc` would.
        let responder = tokio::spawn(async move {
            let mut commands = BufReader::new(self.downstream).lines();
            while let Ok(Some(line)) = commands.next_line().await {
                let Ok(command) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                commands_handle
                    .lock()
                    .unwrap()
                    .push(command.clone() as Value);
                if let Some(response) = reply(&command) {
                    let _ = events.send(response);
                }
            }
        });
        for (delay, event) in std::mem::take(&mut self.injections) {
            let events = self.events.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                events.send_projected(event).await;
            });
        }
        let serving = tokio::spawn(serve(self.server, poll, None, stop_rx, out));
        let mut frames = Vec::new();
        let mut reader = BufReader::new(out_reader).lines();
        while let Ok(Ok(Some(line))) =
            tokio::time::timeout(Duration::from_secs(2), async { reader.next_line().await }).await
        {
            let frame = serde_json::from_str::<Value>(&line).expect("server wrote valid JSON");
            // Answer agent-to-client requests the way a capable client would.
            if frame["method"] == "elicitation/create" {
                if let Some(reply) = on_elicitation(&frame) {
                    replies.lock().unwrap().push_back(reply.to_string());
                }
            }
            frames.push(frame);
        }
        let _ = stop_tx.send(true);
        serving.await.expect("dispatcher task");
        drop(reader);
        responder.abort();
        let commands = commands_seen.lock().unwrap().clone();
        (frames, commands)
    }
}

fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serves_initialize_catalog_and_method_errors_without_native_calls() {
    let mut harness = Harness::new();
    harness.push(request(
        1,
        "initialize",
        json!({"protocolVersion":"2025-03-26"}),
    ));
    harness.push(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    harness.push(request(2, "tools/list", json!({})));
    harness.push(request(3, "does/not/exist", json!({})));
    harness.push(request(4, "tools/call", json!({"name":"nope"})));
    let (frames, _) = harness.run(|_| None).await;

    assert_eq!(frames.len(), 4, "{frames:#?}");
    assert_eq!(frames[0]["id"], 1);
    assert_eq!(frames[0]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(frames[0]["result"]["capabilities"]["tools"], json!({}));
    assert_eq!(
        frames[0]["result"]["capabilities"]["resources"]["subscribe"],
        true
    );
    assert_eq!(frames[1]["id"], 2);
    assert_eq!(frames[1]["result"]["tools"].as_array().unwrap().len(), 8);
    assert_eq!(frames[2]["error"]["code"], -32601);
    assert_eq!(frames[3]["error"]["code"], -32602);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_tool_calls_before_initialize() {
    let mut harness = Harness::new();
    harness.push(request(1, "tools/call", json!({"name":"rpi_state"})));
    let (frames, _) = harness.run(|_| None).await;
    assert_eq!(frames.len(), 1, "{frames:#?}");
    assert_eq!(frames[0]["error"]["code"], -32600);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn correlates_native_state_response_with_the_mcp_request() {
    let mut harness = Harness::new();
    harness.push(request(
        1,
        "initialize",
        json!({"protocolVersion":"2025-06-18"}),
    ));
    harness.push(request(
        2,
        "tools/call",
        json!({"name":"rpi_state","arguments":{}}),
    ));
    let (frames, _) = harness
        .run(|command| {
            (command["type"] == "get_state").then(|| {
                json!({
                    "type":"response",
                    "id": command["id"],
                    "success": true,
                    "data": {"model":"fixture/model","thinkingLevel":"high"},
                })
            })
        })
        .await;

    assert_eq!(frames.len(), 2, "{frames:#?}");
    let result = &frames[1]["result"];
    assert_eq!(frames[1]["id"], 2);
    assert_eq!(result["isError"], false);
    assert_eq!(result["structuredContent"]["model"], "fixture/model");
    assert!(result["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("fixture/model"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lists_and_reads_transcript_and_state_resources() {
    let mut harness = Harness::new();
    harness.push(request(
        1,
        "initialize",
        json!({"protocolVersion":"2025-06-18"}),
    ));
    harness.push(request(2, "resources/list", json!({})));
    harness.push(request(
        3,
        "resources/read",
        json!({"uri":"rpi://session/transcript"}),
    ));
    harness.push(request(
        4,
        "resources/read",
        json!({"uri":"rpi://session/state"}),
    ));
    harness.push(request(
        5,
        "resources/read",
        json!({"uri":"rpi://session/unknown"}),
    ));
    let (frames, _) = harness
        .run(|command| match command["type"].as_str() {
            Some("get_messages") => Some(json!({
                "type":"response",
                "id": command["id"],
                "success": true,
                "data": {"messages": [
                    {"role":"user","content":"hello there"},
                    {"role":"assistant","content":[{"type":"text","text":"hi"}]},
                ]},
            })),
            Some("get_state") => Some(json!({
                "type":"response",
                "id": command["id"],
                "success": true,
                "data": {"model":"fixture/model"},
            })),
            _ => None,
        })
        .await;

    assert_eq!(frames.len(), 5, "{frames:#?}");
    let resources = frames[1]["result"]["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 2);
    assert_eq!(resources[0]["uri"], "rpi://session/transcript");
    assert_eq!(resources[0]["mimeType"], "text/markdown");
    assert_eq!(resources[1]["uri"], "rpi://session/state");

    let transcript = frames[2]["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(transcript.contains("hello there"), "{transcript}");
    assert!(transcript.contains("## assistant"), "{transcript}");

    assert_eq!(
        frames[3]["result"]["contents"][0]["mimeType"],
        "application/json"
    );
    assert!(frames[3]["result"]["contents"][0]["text"]
        .as_str()
        .unwrap()
        .contains("fixture/model"));
    assert_eq!(frames[4]["error"]["code"], -32602);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notifies_subscribed_resources_when_the_run_settles() {
    let mut harness = Harness::new();
    harness.push(request(
        1,
        "initialize",
        json!({"protocolVersion":"2025-06-18"}),
    ));
    harness.push(request(
        2,
        "resources/subscribe",
        json!({"uri":"rpi://session/transcript"}),
    ));
    // The watcher is spawned by subscribe; settle a few times so the test does
    // not depend on that spawn racing the first injected event.
    for step in 1..=5 {
        harness.inject(
            step * 150,
            json!({"type":"agent_settled","outcome":"completed"}),
        );
    }
    let (frames, _) = harness.run(|_| None).await;

    assert_eq!(frames[0]["id"], 1);
    assert_eq!(frames[1]["id"], 2);
    assert_eq!(frames[1]["result"], json!({}));
    let updates: Vec<&Value> = frames
        .iter()
        .filter(|frame| frame["method"] == "notifications/resources/updated")
        .collect();
    assert!(!updates.is_empty(), "{frames:#?}");
    assert_eq!(updates[0]["params"]["uri"], "rpi://session/transcript");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_returns_settled_text_and_reports_progress() {
    let mut harness = Harness::new();
    harness.push(request(
        1,
        "initialize",
        json!({"protocolVersion":"2025-06-18"}),
    ));
    harness.push(request(
        2,
        "tools/call",
        json!({
            "name":"rpi_prompt",
            "arguments":{"message":"say pong"},
            "_meta":{"progressToken":"p1"},
        }),
    ));
    // Acceptance is correlated by request id; the settlement then ends the run.
    harness.inject(
        200,
        json!({"type":"message_update","eventType":"text_delta","delta":"你"}),
    );
    harness.inject(
        400,
        json!({"type":"message_update","eventType":"text_delta","delta":"🌊 pong"}),
    );
    harness.inject(
        600,
        json!({"type":"agent_settled","outcome":"completed","finalText":"你🌊 pong"}),
    );
    let (frames, _) = harness
        .run(|command| {
            (command["type"] == "prompt").then(|| {
                json!({
                    "type":"response",
                    "id": command["id"],
                    "success": true,
                    "data": {"accepted": true},
                })
            })
        })
        .await;

    let result = frames
        .iter()
        .find(|frame| frame["id"] == 2)
        .expect("prompt response")
        .clone();
    assert_eq!(result["result"]["isError"], false, "{result:#?}");
    assert_eq!(
        result["result"]["structuredContent"]["outcome"],
        "completed"
    );
    assert!(result["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("你🌊 pong"));
    // Progress notifications only appear when the client supplies a token.
    let progress: Vec<&Value> = frames
        .iter()
        .filter(|frame| frame["method"] == "notifications/progress")
        .collect();
    assert_eq!(
        progress
            .iter()
            .map(|frame| &frame["params"]["progress"])
            .collect::<Vec<_>>(),
        vec![&json!(1), &json!(7)]
    );
    for frame in progress {
        assert_eq!(frame["params"]["progressToken"], "p1");
    }
}

#[tokio::test]
async fn prompt_progress_includes_text_beyond_the_result_prefix() {
    const LIMIT: usize = 256 * 1024;
    let mut harness = Harness::new();
    harness.push(request(1, "initialize", json!({})));
    harness.push(request(
        2,
        "tools/call",
        json!({
            "name":"rpi_prompt","arguments":{"message":"fixture"},
            "_meta":{"progressToken":"long"}
        }),
    ));
    let prefix = "x".repeat(LIMIT - 1);
    let expected = format!("{prefix}\n[truncated]");
    let events = harness.events.clone();
    let (frames, _) = harness.run(move |command| {
        if command["type"] == "prompt" {
            events.send(json!({"type":"response","id":command["id"],"success":true,"data":{"accepted":true}})).unwrap();
            for delta in [prefix.as_str(), "🌊", "tail"] {
                events.send(json!({"type":"message_update","eventType":"text_delta","delta":delta})).unwrap();
            }
            events.send(json!({"type":"agent_settled","outcome":"completed"})).unwrap();
        }
        None
    }).await;
    let result = &frames.iter().find(|frame| frame["id"] == 2).unwrap()["result"];
    assert_eq!(result["structuredContent"]["text"], expected);
    let progress = frames
        .iter()
        .filter(|frame| frame["method"] == "notifications/progress")
        .map(|frame| frame["params"]["progress"].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        progress,
        [(LIMIT - 1) as u64, LIMIT as u64, (LIMIT + 4) as u64]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn denies_permission_dialogs_instead_of_hanging() {
    let mut harness = Harness::new();
    harness.push(request(
        1,
        "initialize",
        json!({"protocolVersion":"2025-06-18"}),
    ));
    harness.push(request(
        2,
        "tools/call",
        json!({"name":"rpi_prompt","arguments":{"message":"run a command"}}),
    ));
    harness.inject(
        200,
        json!({
            "type":"ui_dialog_request",
            "requestId":"d1",
            "title":"Allow bash?",
            "options":["Allow","Deny"],
        }),
    );
    harness.inject(
        500,
        json!({"type":"agent_settled","outcome":"completed","finalText":"done"}),
    );
    let (frames, commands) = harness
        .run(|command| {
            (command["type"] == "prompt").then(|| {
                json!({
                    "type":"response",
                    "id": command["id"],
                    "success": true,
                    "data": {"accepted": true},
                })
            })
        })
        .await;

    let denial = commands
        .iter()
        .find(|command| command["type"] == "ui_dialog_response")
        .expect("dispatcher answers the native dialog");
    assert_eq!(denial["requestId"], "d1");
    assert_eq!(denial["cancelled"], true);

    let result = frames
        .iter()
        .find(|frame| frame["id"] == 2)
        .expect("prompt response")
        .clone();
    assert_eq!(result["result"]["isError"], false, "{result:#?}");
    assert_eq!(
        result["result"]["structuredContent"]["deniedApprovals"][0],
        "Allow bash?"
    );
    assert!(result["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("denied 1 approval request"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compacts_context_and_returns_the_summary() {
    let mut harness = Harness::new();
    harness.push(request(
        1,
        "initialize",
        json!({"protocolVersion":"2025-06-18"}),
    ));
    harness.push(request(
        2,
        "tools/call",
        json!({"name":"rpi_compact","arguments":{}}),
    ));
    harness.inject(
        300,
        json!({
            "type":"agent_settled",
            "outcome":"compacted",
            "summary":"Earlier work summarized.",
        }),
    );
    let (frames, commands) = harness
        .run(|command| {
            (command["type"] == "compact").then(|| {
                json!({
                    "type":"response",
                    "id": command["id"],
                    "success": true,
                    "data": {"accepted": true},
                })
            })
        })
        .await;

    assert!(
        commands.iter().any(|command| command["type"] == "compact"),
        "{commands:#?}"
    );
    let result = frames
        .iter()
        .find(|frame| frame["id"] == 2)
        .expect("compact response")
        .clone();
    assert_eq!(result["result"]["isError"], false, "{result:#?}");
    assert_eq!(
        result["result"]["structuredContent"]["outcome"],
        "completed"
    );
    assert!(result["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("Earlier work summarized."));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answers_approval_dialogs_through_elicitation() {
    let mut harness = Harness::new();
    harness.push(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {"elicitation": {}},
        },
    }));
    harness.push(request(
        2,
        "tools/call",
        json!({"name":"rpi_prompt","arguments":{"message":"run a command"}}),
    ));
    harness.inject(
        200,
        json!({
            "type":"ui_dialog_request",
            "requestId":"d1",
            "title":"Allow bash?",
            "ui":{"kind":"selector","options":["Allow","Deny"]},
        }),
    );
    harness.inject(
        700,
        json!({"type":"agent_settled","outcome":"completed","finalText":"done"}),
    );
    let (frames, commands) = harness
        .run(|command| {
            (command["type"] == "prompt").then(|| {
                json!({
                    "type":"response",
                    "id": command["id"],
                    "success": true,
                    "data": {"accepted": true},
                })
            })
        })
        .await;

    // The dialog became an elicitation request with the offered choices.
    let elicitation = frames
        .iter()
        .find(|frame| frame["method"] == "elicitation/create")
        .expect("elicitation request");
    assert_eq!(
        elicitation["params"]["requestedSchema"]["properties"]["choice"]["enum"],
        json!(["Allow", "Deny"])
    );

    // The answered choice reached the native host, not a denial.
    let response = commands
        .iter()
        .find(|command| command["type"] == "ui_dialog_response")
        .unwrap_or_else(|| panic!("native dialog response missing; commands={commands:#?}"));
    assert_eq!(response["answer"]["values"], json!(["Allow"]));
    assert!(response.get("cancelled").is_none(), "{response}");

    // The prompt still settles and reports no denial.
    let result = frames
        .iter()
        .find(|frame| frame["id"] == 2)
        .expect("prompt response")
        .clone();
    assert_eq!(result["result"]["isError"], false, "{result:#?}");
    assert!(
        result["result"]["structuredContent"]
            .get("deniedApprovals")
            .is_none(),
        "{result:#?}"
    );
}

fn pending_elicitation_prompt() -> Harness {
    let mut harness = Harness::new();
    harness.push(request(
        1,
        "initialize",
        json!({"protocolVersion":"2025-06-18","capabilities":{"elicitation":{}}}),
    ));
    harness.push(request(
        2,
        "tools/call",
        json!({"name":"rpi_prompt","arguments":{"message":"fixture"}}),
    ));
    harness
}

fn accept_prompt_with_dialog(events: &TestEvents, command: &Value) -> Option<Value> {
    events
        .send(json!({
            "type":"ui_dialog_request",
            "requestId":"pending-dialog",
            "title":"Choose a fixture value",
            "ui":{"kind":"input","timeout":300},
        }))
        .unwrap();
    Some(json!({
        "type":"response","id":command["id"],"success":true,
        "data":{"accepted":true},
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_prompt_settles_without_an_elicitation_reply() {
    let harness = pending_elicitation_prompt();
    let events = harness.events.clone();
    let (frames, commands) = harness
        .run_with_elicitation(
            move |command| match command["type"].as_str() {
                Some("prompt") => accept_prompt_with_dialog(&events, command),
                Some("abort") => Some(json!({"type":"agent_settled","outcome":"aborted"})),
                _ => None,
            },
            |_| {
                Some(json!({
                    "jsonrpc":"2.0",
                    "method":"notifications/cancelled",
                    "params":{"requestId":2},
                }))
            },
        )
        .await;

    assert!(commands.iter().any(|frame| frame["type"] == "abort"));
    assert!(!commands
        .iter()
        .any(|frame| frame["type"] == "ui_dialog_response"));
    let response = frames
        .iter()
        .find(|frame| frame["id"] == 2)
        .expect("the settled prompt must return while elicitation is unanswered");
    assert_eq!(
        response["result"]["structuredContent"]["error"],
        "prompt cancelled"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_close_finishes_a_prompt_waiting_on_elicitation() {
    let harness = pending_elicitation_prompt();
    let events = harness.events.clone();
    let host = harness.events.clone();
    let (frames, commands) = harness
        .run_with_elicitation(
            move |command| {
                if command["type"] == "prompt" {
                    accept_prompt_with_dialog(&events, command)
                } else {
                    None
                }
            },
            move |_| {
                let host = host.clone();
                tokio::spawn(async move {
                    host.send_projected(json!({"type":"host_closed"})).await;
                });
                None
            },
        )
        .await;

    assert!(!commands
        .iter()
        .any(|frame| frame["type"] == "ui_dialog_response"));
    let response = frames
        .iter()
        .find(|frame| frame["id"] == 2)
        .expect("native closure must complete the call while elicitation is unanswered");
    assert_eq!(
        response["result"]["structuredContent"]["error"],
        "rpi session ended before the prompt completed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unanswerable_dialogs_are_still_denied() {
    let mut harness = Harness::new();
    harness.push(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {"protocolVersion":"2025-06-18","capabilities":{"elicitation":{}}},
    }));
    harness.push(request(
        2,
        "tools/call",
        json!({"name":"rpi_prompt","arguments":{"message":"run a command"}}),
    ));
    // A plain message dialog has no answerable shape.
    harness.inject(
        200,
        json!({
            "type":"ui_dialog_request",
            "requestId":"d2",
            "title":"Note",
            "ui":{"kind":"message","message":"heads up"},
        }),
    );
    harness.inject(
        700,
        json!({"type":"agent_settled","outcome":"completed","finalText":"done"}),
    );
    let (frames, commands) = harness
        .run(|command| {
            (command["type"] == "prompt").then(|| {
                json!({
                    "type":"response",
                    "id": command["id"],
                    "success": true,
                    "data": {"accepted": true},
                })
            })
        })
        .await;

    assert!(
        !frames
            .iter()
            .any(|frame| frame["method"] == "elicitation/create"),
        "a shapeless dialog must not become an elicitation"
    );
    let response = commands
        .iter()
        .find(|command| command["type"] == "ui_dialog_response")
        .expect("native dialog response");
    assert_eq!(response["cancelled"], true);
    let result = frames
        .iter()
        .find(|frame| frame["id"] == 2)
        .expect("prompt response")
        .clone();
    assert_eq!(
        result["result"]["structuredContent"]["deniedApprovals"][0],
        "Note"
    );
}

#[tokio::test(start_paused = true)]
async fn stdio_shutdown_retires_a_partially_written_frame() {
    use tokio::io::AsyncReadExt;
    use tokio::sync::mpsc;

    for host_stop in [false, true] {
        let harness = Harness::new();
        let (out, mut peer) = tokio::io::duplex(1);
        let (input, mut pending) = mpsc::unbounded_channel();
        let (stop, stopped) = watch::channel(false);
        input
            .send(request(1, "initialize", json!({})).to_string())
            .unwrap();
        let server = serve(
            harness.server,
            || {
                Ok(match pending.try_recv() {
                    Ok(line) => InputLine::Line(line),
                    Err(mpsc::error::TryRecvError::Empty) => InputLine::Pending,
                    Err(mpsc::error::TryRecvError::Disconnected) => InputLine::Eof,
                })
            },
            None,
            stopped,
            out,
        );
        let client = async {
            assert_eq!(peer.read_u8().await.unwrap(), b'{');
            if host_stop {
                stop.send_replace(true);
            } else {
                drop(input);
                return (peer, None);
            }
            (peer, Some(input))
        };
        let (code, (_peer, _input)) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(server, client)
        })
        .await
        .expect("an unread pipe must not block shutdown");
        assert_eq!(code, i32::from(!host_stop));
    }
}

#[tokio::test(start_paused = true)]
async fn stdio_shutdown_recovers_when_the_output_queue_hides_eof() {
    let harness = Harness::new();
    let (out, _peer) = tokio::io::duplex(1);
    let (_stop, stopped) = watch::channel(false);
    let mut requests = (0..80).map(|id| request(id, "ping", json!({})).to_string());
    let start = tokio::time::Instant::now();
    let code = tokio::time::timeout(
        Duration::from_secs(35),
        serve(
            harness.server,
            || Ok(requests.next().map_or(InputLine::Eof, InputLine::Line)),
            None,
            stopped,
            out,
        ),
    )
    .await
    .expect("a full queue must not block detection of stdout failure");
    assert_eq!(code, 1);
    assert_eq!(start.elapsed(), Duration::from_secs(30));
    assert!(
        requests.next().is_some(),
        "the fixture must block before reading EOF"
    );
}

#[tokio::test(start_paused = true)]
async fn stdio_shutdown_drains_a_delayed_tool_result_for_a_half_closed_reader() {
    let Harness {
        server,
        events,
        downstream,
        ..
    } = Harness::new();
    let (out, peer) = tokio::io::duplex(32);
    let (_stop, stopped) = watch::channel(false);
    let mut input = [
        request(1, "initialize", json!({})),
        request(2, "tools/call", json!({"name":"rpi_state","arguments":{}})),
    ]
    .into_iter();
    let serving = serve(
        server,
        || {
            Ok(input
                .next()
                .map_or(InputLine::Eof, |line| InputLine::Line(line.to_string())))
        },
        None,
        stopped,
        out,
    );
    let native = async {
        let mut commands = BufReader::new(downstream).lines();
        let command: Value =
            serde_json::from_str(&commands.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(command["type"], "get_state");
        tokio::time::sleep(Duration::from_secs(3)).await;
        events
            .send(json!({"type":"response","id":command["id"],"success":true,
            "data":{"model":"fixture/model"}}))
            .unwrap();
        // Keep the native pipe open until the server has joined.
        commands
    };
    let reader = async {
        let mut lines = BufReader::new(peer).lines();
        let mut output = Vec::new();
        while let Some(line) = lines.next_line().await.unwrap() {
            output.push(serde_json::from_str::<Value>(&line).unwrap());
        }
        output
    };
    let (code, _commands, frames) = tokio::time::timeout(Duration::from_secs(7), async {
        tokio::join!(serving, native, reader)
    })
    .await
    .unwrap();
    assert_eq!(code, 0);
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["id"], 1);
    assert_eq!(frames[1]["id"], 2);
    assert_eq!(
        frames[1]["result"]["structuredContent"]["model"],
        "fixture/model"
    );
}

#[tokio::test]
async fn immediate_mcp_cancellation_prevents_prompt_and_compaction() {
    for (tool, command) in [("rpi_prompt", "prompt"), ("rpi_compact", "compact")] {
        check_immediate_cancellation(tool, command).await;
    }
}

async fn check_immediate_cancellation(tool: &str, run_command: &str) {
    let Harness {
        server,
        events,
        downstream,
        ..
    } = Harness::new();
    let (out, peer) = tokio::io::duplex(8192);
    let (_stop, stopped) = watch::channel(false);
    let mut inputs = [
        request(1, "initialize", json!({})),
        request(
            2,
            "tools/call",
            json!({"name":tool,"arguments":{"message":"cancel before dispatch"}}),
        ),
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}),
    ]
    .into_iter();
    let serving = serve(
        server,
        || {
            Ok(inputs
                .next()
                .map_or(InputLine::Eof, |line| InputLine::Line(line.to_string())))
        },
        None,
        stopped,
        out,
    );
    let native = async {
        let mut commands = BufReader::new(downstream).lines();
        let mut observed = Vec::new();
        while let Some(line) = commands.next_line().await.unwrap() {
            let command: Value = serde_json::from_str(&line).unwrap();
            let kind = command["type"].as_str().unwrap();
            observed.push(kind.to_owned());
            if kind == run_command {
                events.send(json!({"type":"response","id":command["id"],"success":true,"data":{"accepted":true}})).unwrap();
                events.send(json!({"type":"agent_settled","outcome":"completed","finalText":"fixture reply"})).unwrap();
            }
        }
        observed
    };
    let reader = async {
        let mut replies = BufReader::new(peer).lines();
        let mut frames = Vec::new();
        while let Some(line) = replies.next_line().await.unwrap() {
            frames.push(serde_json::from_str::<Value>(&line).unwrap());
        }
        frames
    };
    let (code, observed, frames) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(serving, native, reader)
    })
    .await
    .unwrap();
    assert_eq!(code, 0);
    assert!(
        !observed.iter().any(|kind| kind == run_command),
        "native commands: {observed:?}; MCP replies: {frames:?}"
    );
    let response = frames.iter().find(|frame| frame["id"] == 2).unwrap();
    assert_eq!(response["result"]["isError"], true);
    assert_eq!(
        response["result"]["structuredContent"]["error"],
        "prompt cancelled"
    );
}
