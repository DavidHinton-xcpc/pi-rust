// Anchor behaviour: which material names a session, and what a user rename does
// to later anchors. Uses an injected generator, so no model or child process
// takes part.
use super::super::*;
use crate::naming::{TitleGenerator, TitleRequest};
use crate::registry::RegistryEntry;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};
use tokio::io::{AsyncBufReadExt, BufReader};

/// Records every naming request and answers with one fixed reply.
struct FakeTitles {
    reply: Option<String>,
    requests: Mutex<Vec<TitleRequest>>,
    notify: tokio::sync::Notify,
    hold: AtomicBool,
    release: tokio::sync::Semaphore,
}

impl FakeTitles {
    fn new(reply: Option<&str>) -> Arc<Self> {
        Arc::new(Self {
            reply: reply.map(str::to_owned),
            requests: Mutex::new(Vec::new()),
            notify: tokio::sync::Notify::new(),
            hold: AtomicBool::new(false),
            release: tokio::sync::Semaphore::new(0),
        })
    }
    fn requests(&self) -> Vec<TitleRequest> {
        self.requests.lock().unwrap().clone()
    }
    async fn wait_for_requests(&self, count: usize) {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let notified = self.notify.notified();
                if self.requests().len() >= count {
                    return;
                }
                notified.await;
            }
        })
        .await;
    }
}

impl TitleGenerator for FakeTitles {
    fn suggest<'a>(
        &'a self,
        request: TitleRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + 'a>> {
        Box::pin(async move {
            self.requests.lock().unwrap().push(request);
            self.notify.notify_waiters();
            if self.hold.load(Ordering::Relaxed) {
                self.release.acquire().await.ok()?.forget();
            }
            self.reply.clone()
        })
    }
}

const SESSION: &str = "11111111-1111-4111-8111-111111111111";

#[tokio::test]
async fn background_naming_bounds_waiting_jobs_and_prompt_material() {
    let fixture = Fixture::new(None, true, json!({"messages":[]})).await;
    let workers = fixture.service.title_workers.acquire_many(2).await.unwrap();
    let prompt = "素材".repeat(16 * 1024);
    for _ in 0..20 {
        let id = uuid::Uuid::new_v4().to_string();
        fixture
            .service
            .registry
            .write()
            .await
            .upsert(RegistryEntry {
                session_id: id.clone(),
                project_id: None,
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
        fixture
            .service
            .test_register_host(&id, fixture.host.clone())
            .await;
        fixture
            .service
            .spawn_title_name(&id, &fixture.host, super::Anchor::FirstPrompt, &prompt)
            .await;
    }
    let queued = fixture.service.title_in_flight.lock().unwrap().len();
    drop(workers);
    fixture.titles.wait_for_requests(queued).await;
    let requests = fixture.titles.requests();
    fixture.service.drain_title_tasks().await;
    fixture
        .service
        .spawn_title_name(
            SESSION,
            &fixture.host,
            super::Anchor::FirstPrompt,
            "After the queue drained",
        )
        .await;
    fixture.titles.wait_for_requests(queued + 1).await;
    let last_prompt = fixture.titles.requests().pop().unwrap().prompt;
    fixture.service.sessions.write().await.retain(|id, _| id == SESSION);
    fixture.cleanup().await;

    let longest_prompt = requests
        .iter()
        .map(|request| request.prompt.chars().count())
        .max()
        .unwrap();
    assert_eq!(
        (queued, requests.len(), longest_prompt),
        (16, 16, crate::naming::PROMPT_CHARS + 1)
    );
    assert_eq!(last_prompt, "After the queue drained");
}

#[tokio::test]
async fn queued_naming_does_not_read_the_replacement_host() {
    let fixture = Fixture::new(Some("Old title"), true, json!({"messages":[]})).await;
    let replacement = Fixture::new(None, false, json!({"messages":[]})).await;
    let workers = fixture.service.title_workers.acquire_many(2).await.unwrap();
    fixture.prompt("Prompt accepted by the original host").await;
    fixture
        .service
        .test_register_host(SESSION, replacement.host.clone())
        .await;
    drop(workers);
    fixture.service.drain_title_tasks().await;

    let title = fixture.title().await;
    let title_requests = fixture.titles.requests().len();
    let replacement_reads = replacement.native.lock().unwrap().len();
    fixture.cleanup().await;
    replacement.cleanup().await;

    assert_eq!((title_requests, replacement_reads), (0, 0));
    assert_eq!(title.0.as_deref(), Some("Prompt accepted by the original host"));
}

#[tokio::test]
async fn replacement_compaction_can_name_while_original_naming_is_queued() {
    let fixture = Fixture::new(Some("Generated title"), true, json!({"messages":[]})).await;
    let replacement = Fixture::new(
        None,
        false,
        json!({"messages":[{"entryId":"u1","role":"user","preview":"Replacement request"}]}),
    )
    .await;
    let workers = fixture.service.title_workers.acquire_many(2).await.unwrap();
    fixture.prompt("Original request").await;
    fixture
        .service
        .test_register_host(SESSION, replacement.host.clone())
        .await;

    let cwd = fixture.root.join("sessions/cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(
        cwd.join(format!("replacement_{SESSION}.jsonl")),
        format!(
            "{}\n{}\n",
            json!({"kind":"header","version":4,"id":SESSION,"createdAt":0,"cwd":"."}),
            json!({"kind":"entry","type":"compaction","id":"new-anchor","seq":1,"timestamp":1,"summary":"Replacement summary"}),
        ),
    )
    .unwrap();
    *replacement.native_leaf.lock().unwrap() = Some("new-anchor".into());
    let origin = Arc::downgrade(&replacement.host);
    let mut watch = super::CompactionWatch::default();
    for _ in 0..2 {
        fixture
            .service
            .note_compaction_anchor(SESSION, 0, &origin, &mut watch)
            .await;
    }

    drop(workers);
    fixture.service.drain_title_tasks().await;
    let requests = fixture.titles.requests();
    let title = fixture.title().await;
    fixture.cleanup().await;
    replacement.cleanup().await;

    assert_eq!(
        requests.len(),
        1,
        "only the replacement job should generate a title"
    );
    assert_eq!(requests[0].prompt, "Replacement request");
    assert!(requests[0]
        .context
        .as_deref()
        .unwrap()
        .contains("Replacement summary"));
    assert_eq!(title.0.as_deref(), Some("Generated title"));
    assert_eq!(title.1.as_deref(), Some(crate::naming::TITLE_SOURCE_AUTO));
}

#[tokio::test]
async fn closing_the_original_host_cancels_its_active_naming() {
    let fixture = Fixture::new(Some("Old title"), true, json!({"messages":[]})).await;
    fixture.titles.hold.store(true, Ordering::Relaxed);
    fixture.prompt("Keep the accepted prompt title").await;
    fixture.titles.wait_for_requests(1).await;
    assert_eq!(fixture.titles.requests().len(), 1);
    fixture.host.shutdown().await;

    let stopped = tokio::time::timeout(
        Duration::from_secs(1),
        fixture.service.drain_title_tasks(),
    )
    .await
    .is_ok();
    fixture.titles.release.add_permits(1);
    fixture.service.drain_title_tasks().await;
    let title = fixture.title().await;
    fixture.cleanup().await;

    assert!(stopped, "closing the native host left the naming worker active");
    assert_eq!(title.0.as_deref(), Some("Keep the accepted prompt title"));
}

#[tokio::test]
async fn a_title_generated_by_a_replaced_host_is_discarded() {
    let fixture = Fixture::new(Some("Old title"), true, json!({"messages":[]})).await;
    let replacement = Fixture::new(None, false, json!({"messages":[]})).await;
    fixture.titles.hold.store(true, Ordering::Relaxed);
    fixture.prompt("Keep this prompt title").await;
    fixture.titles.wait_for_requests(1).await;
    assert_eq!(fixture.titles.requests().len(), 1);
    fixture
        .service
        .test_register_host(SESSION, replacement.host.clone())
        .await;
    fixture.titles.release.add_permits(1);
    fixture.service.drain_title_tasks().await;

    let title = fixture.title().await;
    fixture.cleanup().await;
    replacement.cleanup().await;
    assert_eq!(title.0.as_deref(), Some("Keep this prompt title"));
}

#[tokio::test]
async fn shutdown_cancels_active_naming_and_prevents_queued_requests() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct BlockingTitle {
        started: tokio::sync::Semaphore,
        calls: AtomicUsize,
        cancelled: AtomicUsize,
    }
    impl TitleGenerator for BlockingTitle {
        fn suggest<'a>(
            &'a self,
            _request: TitleRequest,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send + 'a>>
        {
            Box::pin(async move {
                struct Completion<'a>(&'a AtomicUsize);
                impl Drop for Completion<'_> {
                    fn drop(&mut self) {
                        self.0.fetch_add(1, Ordering::Relaxed);
                    }
                }
                let _completion = Completion(&self.cancelled);
                self.calls.fetch_add(1, Ordering::Relaxed);
                self.started.add_permits(1);
                std::future::pending().await
            })
        }
    }

    let root = tempfile::tempdir().unwrap();
    let titles = Arc::new(BlockingTitle {
        started: tokio::sync::Semaphore::new(0),
        calls: AtomicUsize::new(0),
        cancelled: AtomicUsize::new(0),
    });
    let service = Service::new(BackendConfig {
        project: root.path().to_owned(),
        registry: root.path().join("sessions.json"),
        session_dir: Some(root.path().join("sessions")),
        auto_names: true,
        title_generator: Some(titles.clone()),
        ..Default::default()
    })
    .unwrap();
    let mut fixtures = Vec::new();
    for id in [
        SESSION,
        "22222222-2222-4222-8222-222222222222",
        "33333333-3333-4333-8333-333333333333",
    ] {
        service
            .registry
            .write()
            .await
            .upsert(RegistryEntry {
                session_id: id.into(),
                project_id: None,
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
        let fixture = Fixture::new(None, false, json!({"messages":[]})).await;
        service.test_register_host(id, fixture.host.clone()).await;
        service
            .spawn_title_name(id, &fixture.host, super::Anchor::FirstPrompt, "Path cleanup")
            .await;
        fixtures.push(fixture);
    }
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        titles.started.acquire_many(2),
    )
    .await
    .expect("two naming requests did not start")
    .unwrap()
    .forget();

    service.shutdown().await;

    assert_eq!(
        titles.cancelled.load(Ordering::Relaxed),
        2,
        "active naming outlived shutdown"
    );
    assert_eq!(
        titles.calls.load(Ordering::Relaxed),
        2,
        "queued naming started during shutdown"
    );
    assert!(service.title_in_flight.lock().unwrap().is_empty());
    for fixture in fixtures {
        fixture.cleanup().await;
    }
}

struct Fixture {
    root: PathBuf,
    service: Arc<Service>,
    titles: Arc<FakeTitles>,
    host: Arc<HostSession>,
    native: Arc<Mutex<Vec<Value>>>,
    native_leaf: Arc<Mutex<Option<String>>>,
    reject_next_prompt: Arc<AtomicBool>,
    responder: tokio::task::JoinHandle<()>,
}

impl Fixture {
    async fn new(reply: Option<&str>, auto_names: bool, summaries: Value) -> Self {
        let root = std::env::temp_dir().join(format!("rpi-naming-svc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("sessions")).unwrap();
        let titles = FakeTitles::new(reply);
        let service = Service::new(BackendConfig {
            project: root.clone(),
            registry: root.join("sessions.json"),
            session_dir: Some(root.join("sessions")),
            rpi_bin: root.join("must-not-launch"),
            auto_names,
            title_generator: Some(titles.clone()),
            ..Default::default()
        })
        .unwrap();
        let (host_side, peer) = tokio::io::duplex(64 * 1024);
        let (session, replies) = HostSession::test_connection_with_ready(
            host_side,
            32,
            json!({
                "type":"ready",
                "supportedCommands":["prompt","get_state","get_message_summaries"],
                "semantics":{"executionLifecycle":"correlated-v1"}
            }),
        );
        service.test_register_host(SESSION, session.clone()).await;
        service
            .registry
            .write()
            .await
            .upsert(RegistryEntry {
                session_id: SESSION.into(),
                project_id: None,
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
        // The host writes commands into the duplex; this fixture answers them in
        // memory through the test event channel, exactly like a native peer.
        let native = Arc::new(Mutex::new(Vec::new()));
        let record = native.clone();
        let native_leaf = Arc::new(Mutex::new(None::<String>));
        let leaf = native_leaf.clone();
        let reject_next_prompt = Arc::new(AtomicBool::new(false));
        let reject = reject_next_prompt.clone();
        let responder = tokio::spawn(async move {
            let mut lines = BufReader::new(peer).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(request) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                record.lock().unwrap().push(request.clone());
                if request["type"] == "prompt" && reject.swap(false, Ordering::Relaxed) {
                    let _ = replies.send(json!({
                        "type":"response",
                        "id":request["id"],
                        "success":false,
                        "error":"fixture rejected the prompt"
                    }));
                    continue;
                }
                let data = match request["type"].as_str() {
                    Some("prompt") => json!({"accepted": true}),
                    Some("get_state") => json!({"leafId": *leaf.lock().unwrap()}),
                    Some("get_message_summaries") => {
                        let current = leaf.lock().unwrap().clone();
                        if let Some(pinned) = request["leafId"]
                            .as_str()
                            .filter(|pinned| Some(*pinned) != current.as_deref())
                        {
                            let Some(messages) = current
                                .as_deref()
                                .and_then(|id| summaries["ancestorPreviews"][id].get(pinned))
                            else {
                                let _ = replies.send(json!({
                                    "type":"response",
                                    "id":request["id"],
                                    "success":false,
                                    "error":"branch_changed: snapshot leaf is no longer on the selected branch"
                                }));
                                continue;
                            };
                            json!({"leafId":pinned,"messages":messages})
                        } else {
                            let mut page = summaries.clone();
                            page["leafId"] = json!(current);
                            page
                        }
                    }
                    _ => json!({}),
                };
                let _ = replies.send(json!({
                    "type":"response",
                    "id":request["id"],
                    "success":true,
                    "data":data
                }));
            }
        });
        Self {
            root,
            service,
            titles,
            host: session,
            native,
            native_leaf,
            reject_next_prompt,
            responder,
        }
    }

    async fn title(&self) -> (Option<String>, Option<String>) {
        let registry = self.service.registry.read().await;
        let entry = registry.get(SESSION).unwrap();
        (entry.title.clone(), entry.title_source.clone())
    }

    async fn send_prompt(&self, message: &str) -> (ReplyKind, Value) {
        let request = ApiCommand {
            kind: "prompt".into(),
            id: None,
            payload: serde_json::Map::from_iter([("message".to_string(), json!(message))]),
        };
        super::command(&self.service, SESSION.into(), request).await
    }

    async fn prompt(&self, message: &str) {
        let (kind, value) = self.send_prompt(message).await;
        assert_eq!(kind, ReplyKind::Success, "{value}");
        assert_eq!(value["success"], true);
        // A real native host streams a correlated execution lifecycle. The
        // fixture must settle it before the next prompt is admitted. The host
        // rewrites the outbound id to its own request id, so use the id present
        // on the command the native peer received.
        let native_request = {
            let requests = self.native.lock().unwrap();
            requests
                .iter()
                .rev()
                .find(|request| request["type"] == "prompt")
                .map(|request| request["id"].clone())
                .expect("native prompt request")
        };
        let events = self.host.test_events();
        events
            .send_projected(json!({
                "type":"execution_started",
                "executionId":"execution",
                "requestId":native_request,
                "lane":"main"
            }))
            .await;
        events
            .send_projected(json!({
                "type":"agent_settled",
                "executionId":"execution",
                "requestId":native_request,
                "lane":"main",
                "outcome":"completed"
            }))
            .await;
    }

    /// Wait until the naming worker stored a generated title.
    async fn wait_for_auto_title(&self) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if self.title().await.1.as_deref() == Some(crate::naming::TITLE_SOURCE_AUTO) {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("generated title was stored");
    }

    async fn cleanup(self) {
        self.responder.abort();
        self.host.shutdown().await;
        self.service.shutdown().await;
        drop(self.service);
        std::fs::remove_dir_all(self.root).unwrap();
    }
}

#[tokio::test]
async fn a_rejected_prompt_does_not_consume_the_first_naming_anchor() {
    let fixture = Fixture::new(Some("Accepted title"), true, json!({"messages":[]})).await;
    fixture.reject_next_prompt.store(true, Ordering::Relaxed);
    let (kind, response) = fixture.send_prompt("Rejected prompt").await;
    assert_eq!(kind, ReplyKind::Success);
    assert_eq!(response["success"], false);
    let title_after_rejection = fixture.title().await;

    fixture.prompt("Accepted prompt").await;
    fixture.wait_for_auto_title().await;
    let requests = fixture.titles.requests();
    fixture.cleanup().await;

    assert_eq!(requests.len(), 1);
    assert_eq!(
        (title_after_rejection, requests[0].prompt.as_str()),
        ((None, None), "Accepted prompt")
    );
}

#[tokio::test]
async fn a_title_write_failure_preserves_the_native_prompt_acknowledgement() {
    let fixture = Fixture::new(Some("Unused title"), true, json!({"messages":[]})).await;
    let path = fixture.service.config.registry.clone();
    let backup = path.with_extension("backup");
    std::fs::rename(&path, &backup).unwrap();
    std::fs::create_dir(&path).unwrap();

    let (kind, response) = fixture.send_prompt("An accepted prompt").await;
    let title = fixture.title().await;

    std::fs::remove_dir(&path).unwrap();
    std::fs::rename(backup, &path).unwrap();
    fixture.cleanup().await;

    assert_eq!(kind, ReplyKind::Success, "{response}");
    assert_eq!(response["success"], true);
    assert_eq!(title, (None, None));
}

#[tokio::test]
async fn first_prompt_names_the_session_from_that_prompt() {
    let fixture = Fixture::new(Some("OAuth login fix"), true, json!({"messages":[]})).await;
    fixture.prompt("Fix the OAuth login redirect loop").await;

    fixture.titles.wait_for_requests(1).await;
    let requests = fixture.titles.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].prompt, "Fix the OAuth login redirect loop");
    // A fresh session inherits nothing.
    assert!(requests[0].context.is_none());
    fixture.wait_for_auto_title().await;
    assert_eq!(
        fixture.title().await,
        (Some("OAuth login fix".into()), Some("auto".into()))
    );
    fixture.cleanup().await;
}

#[tokio::test]
async fn a_later_prompt_never_renames_and_a_failed_generation_keeps_the_placeholder() {
    let fixture = Fixture::new(None, true, json!({"messages":[]})).await;
    fixture
        .prompt("Fix the OAuth login redirect loop")
        .await;
    fixture.titles.wait_for_requests(1).await;
    assert_eq!(fixture.title().await.0.as_deref(), Some("Fix the OAuth login redirect loop"));

    fixture.prompt("Now add a regression test").await;
    // Only the first prompt is an anchor.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(fixture.titles.requests().len(), 1);
    assert_eq!(
        fixture.title().await,
        (
            Some("Fix the OAuth login redirect loop".into()),
            Some("prompt".into())
        )
    );
    fixture.cleanup().await;
}

#[tokio::test]
async fn a_user_rename_is_never_replaced_by_a_later_anchor() {
    let fixture = Fixture::new(Some("Generated"), true, json!({"messages":[]})).await;
    fixture.prompt("Fix the OAuth login redirect loop").await;
    fixture.titles.wait_for_requests(1).await;
    fixture.wait_for_auto_title().await;

    rename_session(
        &fixture.service,
        SESSION.into(),
        RenameRequest {
            title: "My own name".into(),
        },
    )
    .await;
    assert_eq!(
        fixture.title().await,
        (Some("My own name".into()), Some("user".into()))
    );

    // A manual rename makes later compaction probes unnecessary.
    let cwd = fixture.root.join("sessions/cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(
        cwd.join(format!("renamed_{SESSION}.jsonl")),
        format!(
            "{}\n{}\n",
            json!({"kind":"header","version":4,"id":SESSION,"createdAt":0,"cwd":"."}),
            json!({"kind":"entry","type":"compaction","id":"c1","seq":1,"timestamp":1,"summary":"Existing work"}),
        ),
    )
    .unwrap();
    let mut watch = super::CompactionWatch::default();
    let origin = Arc::downgrade(&fixture.host);
    fixture
        .service
        .note_compaction_anchor(SESSION, i64::MIN, &origin, &mut watch)
        .await;
    assert!(
        watch.probe.is_none(),
        "watcher looked up the transcript after a user rename"
    );
    fixture.service.drain_title_tasks().await;
    assert_eq!(fixture.title().await.0.as_deref(), Some("My own name"));
    fixture.cleanup().await;
}

#[tokio::test]
async fn naming_can_be_disabled_for_the_service() {
    let fixture = Fixture::new(Some("Generated"), false, json!({"messages":[]})).await;
    fixture.prompt("Fix the OAuth login redirect loop").await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(fixture.titles.requests().is_empty());
    // The prompt placeholder is written either way.
    assert_eq!(
        fixture.title().await,
        (
            Some("Fix the OAuth login redirect loop".into()),
            Some("prompt".into())
        )
    );
    fixture.cleanup().await;
}

#[tokio::test]
async fn fork_prompts_inherit_the_previous_requests_as_context() {
    let prompt = format!("Fix the OAuth login redirect loop {}", "again ".repeat(100));
    let preview = prompt.chars().take(140).collect::<String>().trim_end().to_owned();
    let fixture = Fixture::new(
        Some("Inherited work"),
        true,
        json!({"messages":[
            {"entryId":"u1","role":"user","preview":"Design the schema","timestamp":1,"hasImages":false},
            {"entryId":"u2","role":"user","preview":preview,"timestamp":2,"hasImages":false},
            {"entryId":"u3","role":"user","preview":preview,"timestamp":3,"hasImages":false}
        ]}),
    )
    .await;
    {
        // A fork created by the Web UI still carries its provisional name.
        let mut registry = fixture.service.registry.write().await;
        let mut entry = registry.get(SESSION).unwrap().clone();
        entry.title = Some(format!("Fork of {SESSION}"));
        entry.title_source = Some(crate::naming::TITLE_SOURCE_PLACEHOLDER.into());
        entry.relation = Some("fork".into());
        entry.parent_session_id = Some("source".into());
        registry.upsert(entry).unwrap();
    }
    let cwd = fixture.root.join("sessions/cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(
        cwd.join(format!("fork_{SESSION}.jsonl")),
        format!(
            "{}\n{}\n{}\n{}\n",
            json!({"kind":"header","version":4,"id":SESSION,"createdAt":0,"cwd":"."}),
            json!({"kind":"entry","type":"message","id":"u1","lane":null,"parentId":null,"seq":1,"timestamp":1}),
            json!({"kind":"entry","type":"message","id":"u2","lane":null,"parentId":"u1","seq":2,"timestamp":2}),
            json!({"kind":"entry","type":"message","id":"u3","lane":"main","parentId":"u2","seq":3,"timestamp":3}),
        ),
    )
    .unwrap();
    *fixture.native_leaf.lock().unwrap() = Some("u3".into());
    fixture.prompt(&prompt).await;

    fixture.titles.wait_for_requests(1).await;
    let requests = fixture.titles.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].prompt, prompt.trim());
    let context = requests[0].context.as_deref().expect("inherited context");
    // An inherited request can have exactly the same preview as the new one.
    assert!(context.contains("Design the schema"), "{context}");
    assert_eq!(context.matches(&preview).count(), 1, "{context}");
    fixture.wait_for_auto_title().await;
    assert_eq!(
        fixture.title().await,
        (Some("Inherited work".into()), Some("auto".into()))
    );
    fixture.cleanup().await;
}

#[tokio::test]
async fn a_compacted_fork_names_itself_from_the_inherited_summary() {
    let fixture = Fixture::new(
        Some("Compacted plan"),
        true,
        json!({"messages":[
            {"entryId":"u1","role":"user","preview":"Design the schema","timestamp":1,"hasImages":false}
        ]}),
    )
    .await;
    // The fork inherits a transcript that already carries a compaction.
    let root = fixture.root.join("sessions");
    std::fs::create_dir_all(root.join("cwd")).unwrap();
    std::fs::write(
        root.join("cwd").join(format!("2026_{SESSION}.jsonl")),
        format!(
            "{}\n{}\n{}\n{}\n",
            json!({"kind":"header","version":4,"id":SESSION,"createdAt":0,"cwd":"."}),
            json!({"kind":"entry","type":"compaction","id":"c1","parentId":null,"seq":1,"timestamp":1,"summary":"GOAL: ship the schema", "retainedTail":[],"tokensBefore":3}),
            json!({"kind":"entry","type":"message","id":"active-leaf","parentId":"c1","seq":2,"timestamp":2}),
            json!({"kind":"entry","type":"compaction","id":"other-branch","parentId":null,"seq":3,"timestamp":3,"summary":"DO NOT USE: abandoned branch"})
        ),
    )
    .unwrap();
    {
        let mut registry = fixture.service.registry.write().await;
        let mut entry = registry.get(SESSION).unwrap().clone();
        entry.title = Some(format!("Clone of {SESSION}"));
        entry.title_source = Some(crate::naming::TITLE_SOURCE_PLACEHOLDER.into());
        entry.relation = Some("clone".into());
        registry.upsert(entry).unwrap();
    }
    *fixture.native_leaf.lock().unwrap() = Some("active-leaf".into());
    fixture.prompt("Fix the OAuth login redirect loop").await;

    fixture.titles.wait_for_requests(1).await;
    let requests = fixture.titles.requests();
    let context = requests[0].context.as_deref().expect("inherited summary");
    assert!(context.contains("GOAL: ship the schema"), "{context}");
    assert!(!context.contains("abandoned branch"), "{context}");
    // The summary outranks the older prompts: that is the inherited state.
    assert!(!context.contains("Design the schema"), "{context}");
    fixture.cleanup().await;
}

#[tokio::test]
async fn compaction_names_from_the_last_user_request_and_the_summary() {
    let fixture = Fixture::new(
        Some("Compacted name"),
        true,
        json!({
            "messages":[{"entryId":"u3","role":"user","preview":"Plan a different project"}],
            "ancestorPreviews":{"u3":{"c1":[
                {"entryId":"u2","role":"user","preview":"Fix the OAuth login redirect loop"}
            ]}}
        }),
    )
    .await;
    // The compaction entry was written just now, so its settlement is a naming
    // anchor. The registry already has a prompt placeholder from the first turn.
    {
        let mut registry = fixture.service.registry.write().await;
        let mut entry = registry.get(SESSION).unwrap().clone();
        entry.title = Some("Fix the OAuth login redirect loop".into());
        entry.title_source = Some(crate::naming::TITLE_SOURCE_PROMPT.into());
        registry.upsert(entry).unwrap();
    }
    let root = fixture.root.join("sessions");
    std::fs::create_dir_all(root.join("cwd")).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    std::fs::write(
        root.join("cwd").join(format!("2026_{SESSION}.jsonl")),
        format!(
            "{}\n{}\n{}\n",
            json!({"kind":"header","version":4,"id":SESSION,"createdAt":0,"cwd":"."}),
            json!({"kind":"entry","type":"compaction","id":"c1","seq":1,"timestamp":now,"summary":"GOAL: ship the schema","retainedTail":[],"tokensBefore":3}),
            json!({"kind":"entry","type":"message","id":"u3","parentId":"c1","seq":2,"timestamp":now + 1}),
        ),
    )
    .unwrap();
    let mut watch = super::CompactionWatch::default();
    let origin = Arc::downgrade(&fixture.host);
    *fixture.native_leaf.lock().unwrap() = Some("different-leaf".into());
    fixture.service.note_compaction_anchor(SESSION, now - 1, &origin, &mut watch).await;
    fixture.service.drain_title_tasks().await;
    assert!(fixture.titles.requests().is_empty());

    // Naming can wait in the worker queue until after a later prompt commits.
    *fixture.native_leaf.lock().unwrap() = Some("u3".into());
    fixture.service.note_compaction_anchor(SESSION, now - 1, &origin, &mut watch).await;

    fixture.titles.wait_for_requests(1).await;
    let requests = fixture.titles.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].prompt, "Fix the OAuth login redirect loop");
    let context = requests[0].context.as_deref().expect("compaction summary");
    assert!(context.contains("GOAL: ship the schema"), "{context}");
    {
        let queries = fixture.native.lock().unwrap();
        assert_eq!(queries.len(), 2);
        assert!(queries.iter().all(|query| {
            query["type"] == "get_message_summaries"
                && query["limit"] == 1
                && query["leafId"] == "c1"
        }));
    }
    fixture.wait_for_auto_title().await;
    assert_eq!(
        fixture.title().await,
        (Some("Compacted name".into()), Some("auto".into()))
    );
    fixture.cleanup().await;
}

#[tokio::test]
async fn a_live_session_does_not_rename_again_after_many_other_compactions() {
    let summaries = json!({"messages":[{"entryId":"u1","role":"user","preview":"Original question"}]});
    let original = Fixture::new(None, true, summaries.clone()).await;
    let other = Fixture::new(None, true, summaries).await;
    let other_id = "22222222-2222-4222-8222-222222222222";
    {
        let mut registry = original.service.registry.write().await;
        let mut entry = registry.get(SESSION).unwrap().clone();
        entry.session_id = other_id.into();
        registry.upsert(entry).unwrap();
    }
    original.service.test_register_host(other_id, other.host.clone()).await;
    let mut original_watch = super::CompactionWatch::default();
    let mut other_watch = super::CompactionWatch::default();
    let summary = |id: &str| crate::naming::CompactionSummary {
        entry_id: id.to_owned(),
        summary: "Naming context".into(),
        timestamp: 1,
    };
    *original.native_leaf.lock().unwrap() = Some("original-compaction".into());
    assert!(original.service.prepare_title(SESSION, &original.host, super::Anchor::Compaction, "", Some(original_watch.anchor(summary("original-compaction")))).await.is_some());
    for number in 0..1024 {
        let id = format!("other-compaction-{number}");
        *other.native_leaf.lock().unwrap() = Some(id.clone());
        assert!(original.service.prepare_title(other_id, &other.host, super::Anchor::Compaction, "", Some(other_watch.anchor(summary(&id)))).await.is_some());
    }
    let repeated = original.service.prepare_title(SESSION, &original.host, super::Anchor::Compaction, "", Some(original_watch.anchor(summary("original-compaction")))).await;
    original.cleanup().await;
    other.cleanup().await;
    assert!(repeated.is_none(), "a compaction already used to name a still-live session was admitted again");
}

#[tokio::test]
async fn a_runtime_naming_model_override_reaches_the_naming_child() {
    let fixture = Fixture::new(Some("Generated title"), true, json!({"messages":[]})).await;
    // The Settings panel's model choice is applied live, without a restart.
    fixture
        .service
        .set_naming_settings(true, Some(("anthropic".into(), "claude-sonnet".into())))
        .await
        .unwrap();
    fixture
        .service
        .spawn_title_name(SESSION, &fixture.host, super::Anchor::FirstPrompt, "Fix the parser")
        .await;
    fixture.titles.wait_for_requests(1).await;
    let request = fixture.titles.requests().pop().unwrap();
    fixture.service.drain_title_tasks().await;
    fixture.cleanup().await;

    // The override wins over the session's own binding.
    assert_eq!(request.provider.as_deref(), Some("anthropic"));
    assert_eq!(request.model.as_deref(), Some("claude-sonnet"));
}

#[tokio::test]
async fn runtime_disable_drops_new_naming_jobs_but_keeps_the_placeholder() {
    let fixture = Fixture::new(None, true, json!({"messages":[]})).await;
    fixture
        .service
        .set_naming_settings(false, None)
        .await
        .unwrap();
    let (enabled, model) = fixture.service.naming_settings().await;
    fixture
        .service
        .spawn_title_name(SESSION, &fixture.host, super::Anchor::FirstPrompt, "Fix the parser")
        .await;
    fixture.service.drain_title_tasks().await;

    assert!(!enabled);
    assert_eq!(model, None);
    // No generator call happens: naming never blocks a prompt, and the
    // session simply stays unnamed until naming is turned back on.
    let requests = fixture.titles.requests().len();
    let title = fixture.title().await;
    fixture.cleanup().await;

    assert_eq!(requests, 0);
    assert_eq!(title.0, None, "naming off leaves the session unnamed");
}

#[tokio::test]
async fn the_setter_future_is_send() {
    // An axum handler future must be Send; if the setter's future is not, the
    // settings endpoint cannot exist. This test pins that requirement.
    let fixture = Fixture::new(None, true, json!({"messages":[]})).await;
    let service = fixture.service.clone();
    let handle = tokio::spawn(async move {
        service.set_naming_settings(false, None).await.unwrap();
        service.set_naming_settings(true, Some(("anthropic".into(), "claude-sonnet".into()))).await.unwrap();
    });
    handle.await.unwrap();
    fixture.cleanup().await;
}
