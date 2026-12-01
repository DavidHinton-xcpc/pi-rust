use super::*;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};

struct Fixture {
    root: PathBuf,
    service: Arc<Service>,
    id: String,
}
impl Fixture {
    async fn new() -> Self {
        Self::build(None).await
    }

    /// Retirement cases that need a local Host pick their socket path first:
    /// the service holds a `Weak` to itself, so the field cannot be rewritten
    /// through `Arc::get_mut` afterwards. Local Host sockets are Unix-only.
    #[cfg(unix)]
    async fn with_local_host_socket(socket: PathBuf) -> Self {
        Self::build(Some(socket)).await
    }

    async fn build(local_host_socket: Option<PathBuf>) -> Self {
        // macOS temp_dir can be under /var -> /private/var. Start fixtures at
        // the real directory; production deletion must still reject symlinks.
        let base = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let root = base.join(format!("rpi-retirement-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("sessions")).unwrap();
        let config = BackendConfig {
            project: root.clone(),
            registry: root.join("registry.json"),
            session_dir: Some(root.join("sessions")),
            rpi_bin: root.join("never-spawn.exe"),
            ..BackendConfig::default()
        };
        let service = match local_host_socket {
            Some(socket) => Service::new_with_local_host_socket_for_test(config, socket).unwrap(),
            None => Service::new(config).unwrap(),
        };
        let id = uuid::Uuid::new_v4().to_string();
        service
            .registry
            .write()
            .await
            .upsert(RegistryEntry {
                session_id: id.clone(),
                project_id: Some(service.default_project_id.clone()),
                title: None,
                title_source: None,
                parent_session_id: None,
                fork_entry_id: None,
                relation: None,
                created_at: 1,
                updated_at: 1,
                last_turn_ended_at: None,
            })
            .unwrap();
        Self { root, service, id }
    }
    fn history(&self) -> PathBuf {
        self.root
            .join("sessions")
            .join(format!("2026_{}.jsonl", self.id))
    }
    fn native_files(&self) -> Vec<PathBuf> {
        let primary = self.history();
        std::fs::write(
            &primary,
            format!("{}\n", json!({"kind":"header","version":4,"id":self.id})),
        )
        .unwrap();
        let mut files = vec![primary.clone()];
        for suffix in [".tmp", ".progress.jsonl", ".progress.jsonl.tmp"] {
            let path = PathBuf::from(format!("{}{suffix}", primary.display()));
            std::fs::write(&path, "fixture").unwrap();
            files.push(path);
        }
        let timings = self.service.config.registry.with_extension("tool-timings");
        std::fs::create_dir_all(&timings).unwrap();
        for suffix in [".json", ".json.tmp"] {
            let path = timings.join(format!("{}{suffix}", self.id));
            std::fs::write(&path, "{}").unwrap();
            files.push(path);
        }
        files
    }
    async fn connect(
        &self,
    ) -> (
        Arc<HostSession>,
        crate::host::TestEvents,
        tokio::io::DuplexStream,
    ) {
        let (writer, peer) = tokio::io::duplex(8192);
        let (host, events) = HostSession::test_connection_with_ready(
            writer,
            32,
            json!({"supportedCommands":["get_state","get_history"]}),
        );
        self.service
            .sessions
            .write()
            .await
            .insert(self.id.clone(), host.clone());
        (host, events, peer)
    }
    async fn finish(self) {
        self.service.shutdown().await;
        std::fs::remove_dir_all(self.root).unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn idle_reaper_releases_a_dropped_service_and_exits() {
    let Fixture { service, root, .. } = Fixture::new().await;
    let owner = Arc::downgrade(&service);
    let reaper = service.spawn_idle_reaper(Duration::from_secs(1));
    drop(service);

    let owner_released = owner.upgrade().is_none();
    let result = tokio::time::timeout(Duration::from_secs(2), reaper).await;
    std::fs::remove_dir_all(root).unwrap();
    assert!(owner_released, "idle reaper retained the service");
    result.expect("idle reaper did not exit").unwrap();
}

#[tokio::test]
async fn cancelled_forks_and_clones_release_capacity_while_waiting_for_lifecycle() {
    let f = Fixture::new().await;
    let lifecycle = f.service.session_lifecycle.lock().await;
    let capacity = f.service.resource_workers.available_permits();
    let mut fork = Box::pin(fork_session(
        &f.service,
        f.id.clone(),
        ForkRequest {
            entry_id: Some("saved-entry".into()),
            ..Default::default()
        },
    ));
    let mut clone = Box::pin(clone_session(
        &f.service,
        f.id.clone(),
        ForkRequest::default(),
    ));
    assert!(futures_util::poll!(&mut fork).is_pending());
    assert!(futures_util::poll!(&mut clone).is_pending());
    assert_eq!(f.service.resource_workers.available_permits(), 0);
    drop(fork);
    drop(clone);
    let recovered = f.service.resource_workers.available_permits();
    drop(lifecycle);
    f.finish().await;
    assert_eq!(
        recovered, capacity,
        "cancelled requests still reserved capacity"
    );
}

#[tokio::test]
async fn late_activity_cannot_restore_a_retired_sessions_timestamp() {
    let fixture = Fixture::new().await;
    let (_host, _events, _peer) = fixture.connect().await;
    let state = &fixture.service;
    state.touch_session(&fixture.id).await;
    let mut activity = state.session_activity.write().await;
    let mut touch = Box::pin(state.touch_session(&fixture.id));
    assert!(futures_util::poll!(&mut touch).is_pending());

    // Retirement removes the live host and its activity after native exit.
    // Complete the same bookkeeping while this request waits to refresh it.
    let mut sessions = tokio::time::timeout(Duration::from_secs(1), state.sessions.write())
        .await
        .unwrap();
    assert!(sessions.remove(&fixture.id).is_some());
    assert!(activity.remove(&fixture.id).is_some());
    drop(sessions);
    drop(activity);
    touch.await;

    assert!(
        !state
            .session_activity
            .read()
            .await
            .contains_key(&fixture.id),
        "a retired session regained an activity timestamp"
    );
    fixture.finish().await;
}

fn metadata(archived: Option<bool>) -> MetadataRequest {
    MetadataRequest {
        archived,
        pinned: None,
        tags: None,
    }
}
fn respond(events: &crate::host::TestEvents, request: &Value, data: Value) {
    let _ = events.send(json!({"type":"response","id":request["id"],"success":true,"data":data}));
}
fn idle_peer(
    peer: tokio::io::DuplexStream,
    events: crate::host::TestEvents,
) -> tokio::task::JoinHandle<Vec<String>> {
    tokio::spawn(async move {
        let mut lines = BufReader::new(peer).lines();
        let mut seen = Vec::new();
        while let Ok(Some(line)) = lines.next_line().await {
            let request: Value = serde_json::from_str(&line).unwrap();
            seen.push(request["type"].as_str().unwrap().to_owned());
            let data = match request["type"].as_str().unwrap() {
                "get_state" => {
                    json!({"activeOperation":null,"queue":{"steering":[],"followUp":[]}})
                }
                "get_history" => json!({"openOperations":[]}),
                "stop" => break,
                other => panic!("unexpected command {other}"),
            };
            respond(&events, &request, data);
        }
        seen
    })
}
async fn bounded<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(4), future)
        .await
        .expect("retirement deadline")
}

#[tokio::test]
async fn turn_end_watcher_releases_a_closed_host_after_recording_settlement() {
    let f = Fixture::new().await;
    let (host, events, _peer) = f.connect().await;
    let weak_host = Arc::downgrade(&host);
    f.service.watch_turn_ends(&f.id, &host);
    events
        .send_projected(json!({"type":"agent_settled","outcome":"completed", "timestamp":123}))
        .await;
    host.terminate().await;
    f.service.sessions.write().await.remove(&f.id);
    drop(events);
    drop(host);

    bounded(async {
        while !f.service.turn_end_watchers.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(weak_host.upgrade().is_none());
    let registry = Registry::load(f.service.config.registry.clone()).unwrap();
    let ended_at = registry.get(&f.id).unwrap().last_turn_ended_at;
    assert_eq!(ended_at, Some(123));
    f.finish().await;
}

#[tokio::test]
async fn turn_end_watcher_recovers_a_settlement_published_before_attachment() {
    let f = Fixture::new().await;
    let (host, events, _peer) = f.connect().await;
    events
        .send_projected(json!({"type":"agent_settled","outcome":"completed","timestamp":123}))
        .await;
    host.terminate().await;
    f.service.watch_turn_ends(&f.id, &host);

    bounded(async {
        while !f.service.turn_end_watchers.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let registry = Registry::load(f.service.config.registry.clone()).unwrap();
    assert_eq!(registry.get(&f.id).unwrap().last_turn_ended_at, Some(123));
    f.finish().await;
}

#[tokio::test]
async fn turn_end_watcher_recovers_the_latest_settlement_after_event_queue_lag() {
    let f = Fixture::new().await;
    let (host, events, _peer) = f.connect().await;
    f.service.watch_turn_ends(&f.id, &host);
    let registry_guard = f.service.registry.write().await;
    events
        .send_projected(json!({"type":"agent_settled","outcome":"completed","timestamp":100}))
        .await;
    tokio::task::yield_now().await;
    events
        .send_projected(json!({"type":"agent_settled","outcome":"completed","timestamp":200}))
        .await;
    for _ in 0..64 {
        events
            .send_projected(json!({"type":"message_update"}))
            .await;
    }
    host.terminate().await;
    drop(registry_guard);

    bounded(async {
        while !f.service.turn_end_watchers.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let registry = Registry::load(f.service.config.registry.clone()).unwrap();
    assert_eq!(registry.get(&f.id).unwrap().last_turn_ended_at, Some(200));
    f.finish().await;
}

#[tokio::test]
async fn service_shutdown_flushes_a_retired_hosts_pending_settlement() {
    let f = Fixture::new().await;
    let (host, events, _peer) = f.connect().await;
    f.service.watch_turn_ends(&f.id, &host);
    let registry = f.service.registry.write().await;
    events
        .send_projected(json!({"type":"agent_settled","outcome":"completed","timestamp":321}))
        .await;
    host.terminate().await;
    f.service.sessions.write().await.remove(&f.id);

    let service = Arc::clone(&f.service);
    let mut shutdown = tokio::spawn(async move { service.shutdown().await });
    let completed = tokio::time::timeout(Duration::from_millis(100), &mut shutdown).await;
    assert!(
        completed.is_err(),
        "shutdown completed before the pending settlement could reach disk"
    );
    drop(registry);
    bounded(&mut shutdown).await.unwrap();

    let reopened = Registry::load(f.service.config.registry.clone()).unwrap();
    assert_eq!(reopened.get(&f.id).unwrap().last_turn_ended_at, Some(321));
    f.finish().await;
}

#[tokio::test]
async fn service_shutdown_retries_a_retired_hosts_turn_end_after_registry_recovers() {
    let f = Fixture::new().await;
    let (host, events, _peer) = f.connect().await;
    events
        .send_projected(json!({"type":"agent_settled","outcome":"completed","timestamp":432}))
        .await;
    host.terminate().await;
    f.service.sessions.write().await.remove(&f.id);

    let path = &f.service.config.registry;
    let saved = path.with_extension("original.json");
    std::fs::rename(path, &saved).unwrap();
    // Replacing an existing directory with our atomic registry file fails
    // even when the test user can write to its parent.
    std::fs::create_dir(path).unwrap();
    f.service.watch_turn_ends(&f.id, &host);
    bounded(async {
        while !f.service.turn_end_watchers.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    f.service.shutdown().await;
    std::fs::remove_dir(path).unwrap();
    std::fs::rename(&saved, path).unwrap();
    assert_eq!(
        Registry::load(path.clone())
            .unwrap()
            .get(&f.id)
            .unwrap()
            .last_turn_ended_at,
        None,
    );

    f.service.shutdown().await;
    let reopened = Registry::load(path.clone()).unwrap();
    assert_eq!(reopened.get(&f.id).unwrap().last_turn_ended_at, Some(432));
    f.finish().await;
}

#[tokio::test]
async fn turn_end_watcher_exits_when_the_host_already_closed() {
    let f = Fixture::new().await;
    let (host, _events, _peer) = f.connect().await;
    host.terminate().await;
    f.service.watch_turn_ends(&f.id, &host);
    bounded(async {
        while !f.service.turn_end_watchers.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    f.finish().await;
}

#[tokio::test]
async fn turn_end_watcher_does_not_keep_the_session_map_alive() {
    let f = Fixture::new().await;
    let (host, events, _peer) = f.connect().await;
    let weak_sessions = Arc::downgrade(&f.service.sessions);
    let weak_host = Arc::downgrade(&host);
    f.service.watch_turn_ends(&f.id, &host);
    drop(events);
    drop(host);
    drop(f.service);

    assert!(weak_sessions.upgrade().is_none());
    assert!(weak_host.upgrade().is_none());
    std::fs::remove_dir_all(f.root).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn reopen_disconnected_local_host_requires_saved_history_and_native_writer_lease() {
    use fs2::FileExt;
    use std::os::unix::fs::PermissionsExt;
    use tokio::{io::AsyncWriteExt, net::UnixListener};

    async fn request(socket: &mut BufReader<tokio::net::UnixStream>) -> Value {
        let mut line = String::new();
        socket.read_line(&mut line).await.unwrap();
        serde_json::from_str(&line).unwrap()
    }

    async fn ready(socket: &mut BufReader<tokio::net::UnixStream>, id: &str) {
        let opened = json!({"type":"opened", "host_pid":std::process::id(),
            "agent_id":uuid::Uuid::new_v4().to_string(), "session_id":id});
        socket
            .get_mut()
            .write_all(
                format!("{opened}\n{{\"type\":\"ready\",\"protocol\":\"rpi\"}}\n").as_bytes(),
            )
            .await
            .unwrap();
    }

    let socket_dir = tempfile::Builder::new().prefix("rh").tempdir().unwrap();
    std::fs::set_permissions(socket_dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket_path = socket_dir.path().join("rpc.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();
    let f = Fixture::with_local_host_socket(socket_path).await;
    let id = f.id.clone();
    let history = f.history();
    let lock_path = history.with_extension("jsonl.lock");
    let old_lease = std::fs::File::create(&lock_path).unwrap();
    FileExt::try_lock_exclusive(&old_lease).unwrap();
    let (disconnect, disconnecting) = tokio::sync::oneshot::channel();
    let host = tokio::spawn(async move {
        let mut old = BufReader::new(listener.accept().await.unwrap().0);
        assert_eq!(request(&mut old).await["rpc"]["session_id"], id);
        ready(&mut old, &id).await;
        disconnecting.await.unwrap();
        // An invalid UTF-8 frame ends the old Web read task without EOF.
        old.get_mut().write_all(&[0xff, b'\n']).await.unwrap();
        assert_eq!(old.read_line(&mut String::new()).await.unwrap(), 0);
        drop(old);

        let check_restore = |opening: Value| {
            assert_eq!(opening["rpc"]["session"], json!(history));
            assert!(opening["rpc"]["session_id"].is_null());
        };
        let mut busy = BufReader::new(listener.accept().await.unwrap().0);
        check_restore(request(&mut busy).await);
        let lease = std::fs::File::open(lock_path).unwrap();
        assert!(FileExt::try_lock_exclusive(&lease).is_err());
        busy.get_mut()
            .write_all(b"{\"type\":\"error\",\"message\":\"writer lease is already held\"}\n")
            .await
            .unwrap();
        // Another test can fork while the file is open. Release the lock
        // explicitly even if a child briefly retains the open descriptor.
        FileExt::unlock(&old_lease).unwrap();
        drop(old_lease);
        drop(busy);

        let mut restored = BufReader::new(listener.accept().await.unwrap().0);
        check_restore(request(&mut restored).await);
        FileExt::try_lock_exclusive(&lease).unwrap();
        ready(&mut restored, &id).await;
        assert_eq!(restored.read_line(&mut String::new()).await.unwrap(), 0);
        drop(lease);
    });

    let opened = bounded(open_session(&f.service, f.id.clone())).await;
    assert_eq!(opened.0, ReplyKind::Success, "{opened:?}");
    let old = f.service.live_session(&f.id).await.unwrap();
    disconnect.send(()).unwrap();
    let mut closed = old.closed_receiver();
    bounded(closed.wait_for(|closed| *closed)).await.unwrap();
    assert!(bounded(old.await_resource_exit()).await.is_err());

    let missing = bounded(open_session(&f.service, f.id.clone())).await;
    assert_eq!(missing.0, ReplyKind::Conflict);
    assert!(Arc::ptr_eq(
        &old,
        &f.service.live_session(&f.id).await.unwrap()
    ));
    f.native_files();

    let busy = bounded(open_session(&f.service, f.id.clone())).await;
    assert_eq!(busy.0, ReplyKind::HostUnavailable);
    assert!(busy.1["error"]
        .as_str()
        .unwrap()
        .contains("writer lease is already held"));
    assert!(Arc::ptr_eq(
        &old,
        &f.service.live_session(&f.id).await.unwrap()
    ));

    let (first, second) = bounded(async {
        tokio::join!(
            open_session(&f.service, f.id.clone()),
            open_session(&f.service, f.id.clone())
        )
    })
    .await;
    for (kind, body) in [first, second] {
        assert_eq!(kind, ReplyKind::Success);
        assert_eq!(body["sessionId"], f.id);
        assert_eq!(body["status"], "ready");
    }
    assert!(!Arc::ptr_eq(
        &old,
        &f.service.live_session(&f.id).await.unwrap()
    ));
    f.finish().await;
    bounded(host).await.unwrap();
}

#[tokio::test]
#[cfg(unix)]
async fn local_host_shutdown_persists_correlated_settlement_received_after_write_eof() {
    use std::os::unix::fs::PermissionsExt;
    use tokio::{io::AsyncWriteExt, net::UnixListener};

    let socket_dir = tempfile::Builder::new().prefix("rh").tempdir().unwrap();
    std::fs::set_permissions(socket_dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket_path = socket_dir.path().join("rpc.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();
    let f = Fixture::with_local_host_socket(socket_path).await;
    let id = f.id.clone();
    let native = tokio::spawn(async move {
        let mut socket = BufReader::new(listener.accept().await.unwrap().0);
        let mut opening = String::new();
        socket.read_line(&mut opening).await.unwrap();
        let opening: Value = serde_json::from_str(&opening).unwrap();
        assert_eq!(opening["rpc"]["session_id"], id);
        let opened = json!({"type":"opened","host_pid":std::process::id(),
            "agent_id":uuid::Uuid::new_v4().to_string(),"session_id":id});
        let ready = json!({"type":"ready","protocol":"rpi",
            "semantics":{"executionLifecycle":"correlated-v1"}});
        socket
            .get_mut()
            .write_all(format!("{opened}\n{ready}\n").as_bytes())
            .await
            .unwrap();
        assert_eq!(socket.read_line(&mut String::new()).await.unwrap(), 0);
        let frames = [
            json!({"type":"execution_started","lane":"main","executionId":"closing"}),
            json!({"type":"agent_settled","lane":"main","executionId":"old","timestamp":9999}),
            json!({"type":"agent_settled","lane":"main","executionId":"closing",
                "timestamp":4321,"outcome":"aborted"}),
        ];
        for frame in frames {
            socket
                .get_mut()
                .write_all(format!("{frame}\n").as_bytes())
                .await
                .unwrap();
        }
    });
    let opened = bounded(open_session(&f.service, f.id.clone())).await;
    assert_eq!(opened.0, ReplyKind::Success, "{opened:?}");
    let host = f.service.live_session(&f.id).await.unwrap();
    bounded(f.service.shutdown()).await;
    bounded(native).await.unwrap();

    let registry = Registry::load(f.service.config.registry.clone()).unwrap();
    assert_eq!(registry.get(&f.id).unwrap().last_turn_ended_at, Some(4321));
    let (_, _, events) = host.buffered_replay(Some(0)).await;
    let kinds = events
        .iter()
        .map(|event| event.value["type"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(kinds, ["agent_settled", "host_closed"]);
    assert_eq!(host.snapshot().await.status, "closed");
    std::fs::remove_dir_all(f.root).unwrap();
}

#[tokio::test]
async fn archive_idle_closes_preserves_history_and_restore_never_spawns() {
    let f = Fixture::new().await;
    let files = f.native_files();
    let (host, events, peer) = f.connect().await;
    let peer = idle_peer(peer, events);
    let reply = bounded(session_metadata(
        &f.service,
        f.id.clone(),
        metadata(Some(true)),
    ))
    .await;
    assert_eq!(reply.0, ReplyKind::Success);
    assert_eq!(reply.1["archived"], true);
    assert!(*host.closed_receiver().borrow());
    assert!(f.service.live_session(&f.id).await.is_none());
    assert!(files.iter().all(|p| p.exists()));
    let seen = bounded(peer).await.unwrap();
    assert_eq!(&seen[..2], &["get_state", "get_history"]);
    // Fixture hosts have no child reader; writer can close before best-effort
    // stop is emitted. The closed signal is the service-level exit assertion.
    assert_eq!(
        get_session(&f.service, f.id.clone()).await.1["archived"],
        true
    );
    assert_eq!(
        open_session(&f.service, f.id.clone()).await.1["code"],
        "session_archived"
    );
    let restored = session_metadata(&f.service, f.id.clone(), metadata(Some(false))).await;
    assert_eq!(restored.0, ReplyKind::Success);
    assert_eq!(restored.1["archived"], false);
    assert!(f.service.sessions.read().await.is_empty());
    f.finish().await;
}

#[tokio::test]
async fn bulk_archive_updates_many_sessions_and_skips_unknown() {
    let f = Fixture::new().await;
    let second_id = uuid::Uuid::new_v4().to_string();
    let unknown_id = uuid::Uuid::new_v4().to_string();
    f.service
        .registry
        .write()
        .await
        .upsert(RegistryEntry {
            session_id: second_id.clone(),
            project_id: Some(f.service.default_project_id.clone()),
            title: None,
            title_source: None,
            parent_session_id: None,
            fork_entry_id: None,
            relation: None,
            created_at: 2,
            updated_at: 2,
            last_turn_ended_at: None,
        })
        .unwrap();
    let ids = vec![f.id.clone(), second_id, unknown_id.clone()];
    let reply = bounded(bulk_session_metadata(
        &f.service,
        super::BulkMetadataRequest {
            session_ids: ids.clone(),
            patch: MetadataRequest {
                pinned: None,
                archived: Some(true),
                tags: None,
            },
        },
    ))
    .await;
    assert_eq!(reply.0, ReplyKind::Success);
    assert_eq!(
        reply.1["updated"].as_array().map(Vec::len),
        Some(2),
        "unexpected reply: {reply:?}"
    );
    assert_eq!(reply.1["skipped"][0]["sessionId"], unknown_id);
    assert_eq!(reply.1["skipped"][0]["code"], "session_not_found");
    let registry = f.service.registry.read().await;
    assert!(registry.preferences(&f.id).archived);
    assert!(
        registry
            .preferences(&reply.1["updated"][1].as_str().unwrap())
            .archived
    );
    drop(registry);
    f.finish().await;
}

#[tokio::test]
async fn idle_reaper_closes_expired_host_but_keeps_saved_session() {
    let f = Fixture::new().await;
    let (host, events, peer) = f.connect().await;
    let peer = idle_peer(peer, events);
    f.service.touch_session(&f.id).await;
    f.service.reap_idle_sessions(Duration::from_secs(30)).await;
    assert!(f.service.live_session(&f.id).await.is_some());

    f.service
        .session_activity
        .write()
        .await
        .insert(f.id.clone(), Instant::now() - Duration::from_secs(60));
    f.service.reap_idle_sessions(Duration::from_secs(30)).await;

    assert!(*host.closed_receiver().borrow());
    assert!(f.service.live_session(&f.id).await.is_none());
    assert!(f.service.registry.read().await.get(&f.id).is_some());
    let seen = bounded(peer).await.unwrap();
    assert_eq!(&seen[..2], &["get_state", "get_history"]);
    f.finish().await;
}

#[tokio::test]
async fn idle_reaper_keeps_a_session_touched_during_native_idle_proof() {
    let f = Fixture::new().await;
    let (host, events, peer) = f.connect().await;
    let mut lines = BufReader::new(peer).lines();
    f.service
        .session_activity
        .write()
        .await
        .insert(f.id.clone(), Instant::now() - Duration::from_secs(60));
    let reaper = tokio::spawn({
        let service = f.service.clone();
        async move { service.reap_idle_sessions(Duration::from_secs(30)).await }
    });
    let state: Value =
        serde_json::from_str(&bounded(lines.next_line()).await.unwrap().unwrap()).unwrap();
    assert_eq!(state["type"], "get_state");
    respond(
        &events,
        &state,
        json!({"activeOperation":null,"queue":{"steering":[],"followUp":[]}}),
    );
    let history: Value =
        serde_json::from_str(&bounded(lines.next_line()).await.unwrap().unwrap()).unwrap();
    assert_eq!(history["type"], "get_history");
    assert_eq!(history["limit"], 1);
    f.service.touch_session(&f.id).await;
    respond(&events, &history, json!({"openOperations":[]}));
    bounded(reaper).await.unwrap();

    assert!(!*host.closed_receiver().borrow());
    assert!(f.service.live_session(&f.id).await.is_some());
    drop(lines);
    f.finish().await;
}

#[tokio::test]
async fn idle_reaper_yields_lifecycle_to_requests_between_hosts() {
    let a = Fixture::new().await;
    let b = Fixture::new().await;
    let (_, a_events, a_peer) = a.connect().await;
    let (b_host, b_events, b_peer) = b.connect().await;
    a.service.test_register_host(&b.id, b_host).await;
    {
        let mut activity = a.service.session_activity.write().await;
        let expired = Instant::now() - Duration::from_secs(60);
        activity.insert(a.id.clone(), expired);
        activity.insert(b.id.clone(), expired);
    }
    let reaper = tokio::spawn({
        let service = a.service.clone();
        async move { service.reap_idle_sessions(Duration::from_secs(30)).await }
    });
    let mut a_lines = BufReader::new(a_peer).lines();
    let mut b_lines = BufReader::new(b_peer).lines();
    let (line, a_first) = bounded(async {
        tokio::select! {
            line = a_lines.next_line() => (line, true),
            line = b_lines.next_line() => (line, false),
        }
    })
    .await;
    let (first, second, events) = if a_first {
        (&mut a_lines, &mut b_lines, &a_events)
    } else {
        (&mut b_lines, &mut a_lines, &b_events)
    };
    let state: Value = serde_json::from_str(&line.unwrap().unwrap()).unwrap();
    assert_eq!(state["type"], "get_state");
    // Queue an ordinary lifecycle caller during the first host's idle proof.
    let service = a.service.clone();
    let lifecycle = service.session_lifecycle.lock();
    tokio::pin!(lifecycle);
    assert!(futures_util::poll!(&mut lifecycle).is_pending());
    respond(
        events,
        &state,
        json!({"activeOperation":null,"queue":{"steering":[],"followUp":[]}}),
    );
    let history: Value =
        serde_json::from_str(&bounded(first.next_line()).await.unwrap().unwrap()).unwrap();
    assert_eq!(history["type"], "get_history");
    respond(events, &history, json!({"openOperations":[]}));
    let guard = bounded(async {
        tokio::select! {
            guard = &mut lifecycle => guard,
            line = second.next_line() => panic!("reaper probed another host before queued work: {line:?}"),
        }
    })
    .await;
    bounded(reaper).await.unwrap();
    drop(guard);
    drop(a_lines);
    drop(b_lines);
    a.finish().await;
    b.finish().await;
}

#[tokio::test]
async fn idle_reaper_cancels_stale_dialogs_without_interrupting_running_sessions() {
    let f = Fixture::new().await;
    let (host, events, peer) = f.connect().await;
    let mut lines = BufReader::new(peer).lines();

    // A projected `ui_dialog_request` puts the session in `awaiting_input`.
    // `check_idle_projection` must refuse to retire it (Busy), but the reaper
    // should still deliver an ordinary cancellation so the plugin can settle
    // its tool call and the host can later be released.
    events
        .send_projected(json!({
            "type": "ui_dialog_request",
            "requestId": "ask-stale",
            "toolCallId": "call-1",
            "ui": {"kind": "input", "question": "Paste the URL"},
        }))
        .await;
    assert_eq!(host.snapshot().await.status, "awaiting_input");
    assert_eq!(host.snapshot().await.pending_dialogs.len(), 1);

    f.service
        .session_activity
        .write()
        .await
        .insert(f.id.clone(), Instant::now() - Duration::from_secs(60));

    let reaper = tokio::spawn({
        let service = f.service.clone();
        async move { service.reap_idle_sessions(Duration::from_secs(30)).await }
    });
    // The reaper's idle proof is rejected before any native command is sent,
    // then it cancels the dialog through the normal command path.
    let frame: Value =
        serde_json::from_str(&bounded(lines.next_line()).await.unwrap().unwrap()).unwrap();
    assert_eq!(frame["type"], "ui_dialog_response");
    assert_eq!(frame["requestId"], "ask-stale");
    assert_eq!(frame["cancelled"], true);
    assert!(frame.get("answer").is_none());
    respond(&events, &frame, json!({}));
    let _ = bounded(reaper).await;

    // The host is NOT killed: no `stop` was sent, and the run can settle
    // normally once the plugin observes the cancellation.
    assert!(!*host.closed_receiver().borrow());
    assert!(f.service.live_session(&f.id).await.is_some());
    assert_eq!(host.snapshot().await.status, "awaiting_input");

    // A `running` session must not be touched at all. Drive the projection
    // through a regular event rather than reaching into private host state.
    events
        .send_projected(json!({"type": "agent_start", "runId": "run-1"}))
        .await;
    assert_eq!(host.snapshot().await.status, "running");
    assert_eq!(host.cancel_stale_dialogs().await, Ok(0));
    let cancelled = tokio::time::timeout(Duration::from_millis(20), lines.next_line()).await;
    assert!(
        cancelled.is_err(),
        "a running session must not receive a cancellation"
    );

    drop(lines);
    f.finish().await;
}

#[tokio::test]
async fn idle_reaper_leaves_dialog_open_when_a_request_arrives_during_the_probe() {
    let f = Fixture::new().await;
    let (host, events, peer) = f.connect().await;
    let mut lines = BufReader::new(peer).lines();
    f.service
        .session_activity
        .write()
        .await
        .insert(f.id.clone(), Instant::now() - Duration::from_secs(60));
    let reaper = tokio::spawn({
        let service = f.service.clone();
        async move { service.reap_idle_sessions(Duration::from_secs(30)).await }
    });
    let probe: Value =
        serde_json::from_str(&bounded(lines.next_line()).await.unwrap().unwrap()).unwrap();
    assert_eq!(probe["type"], "get_state");
    events
        .send_projected(json!({"type":"ui_dialog_request","requestId":"new-dialog"}))
        .await;
    bounded(f.service.touch_session(&f.id)).await;
    respond(&events, &probe, json!({"activeOperation":{"id":"run"}}));
    bounded(async {
        tokio::select! {
            biased;
            line = lines.next_line() => panic!("unexpected cancellation: {line:?}"),
            result = reaper => result.unwrap(),
        }
    })
    .await;
    assert_eq!(
        host.snapshot().await.pending_dialogs[0]["requestId"],
        "new-dialog"
    );
    drop(lines);
    f.finish().await;
}

#[tokio::test]
async fn idle_reaper_rechecks_activity_between_dialog_cancellations() {
    let f = Fixture::new().await;
    let (host, events, peer) = f.connect().await;
    let mut lines = BufReader::new(peer).lines();
    for id in ["first", "second"] {
        events
            .send_projected(json!({"type":"ui_dialog_request","requestId":id}))
            .await;
    }
    f.service
        .session_activity
        .write()
        .await
        .insert(f.id.clone(), Instant::now() - Duration::from_secs(60));
    let reaper = tokio::spawn({
        let service = f.service.clone();
        async move { service.reap_idle_sessions(Duration::from_secs(30)).await }
    });
    let first: Value =
        serde_json::from_str(&bounded(lines.next_line()).await.unwrap().unwrap()).unwrap();
    assert_eq!(first["type"], "ui_dialog_response");
    assert_eq!(first["requestId"], "first");
    assert_eq!(first["cancelled"], true);
    bounded(f.service.touch_session(&f.id)).await;
    events
        .send_projected(json!({"type":"ui_dialog_closed","requestId":"first"}))
        .await;
    respond(&events, &first, json!({}));
    bounded(async {
        tokio::select! {
            biased;
            line = lines.next_line() => panic!("unexpected second cancellation: {line:?}"),
            result = reaper => result.unwrap(),
        }
    })
    .await;
    let snapshot = host.snapshot().await;
    assert_eq!(snapshot.pending_dialogs.len(), 1);
    assert_eq!(snapshot.pending_dialogs[0]["requestId"], "second");
    drop(lines);
    f.finish().await;
}

#[tokio::test]
async fn busy_lease_preserves_host_preferences_and_history_for_archive_and_delete() {
    let f = Fixture::new().await;
    let files = f.native_files();
    let (host, _events, peer) = f.connect().await;
    let lease = host.try_run_lease().unwrap();
    let result = session_metadata(&f.service, f.id.clone(), metadata(Some(true))).await;
    assert_eq!(result.0, ReplyKind::Conflict);
    assert_eq!(result.1["code"], "session_busy");
    assert_eq!(
        delete_session(&f.service, f.id.clone()).await.value["code"],
        "session_busy"
    );
    assert!(!f.service.registry.read().await.preferences(&f.id).archived);
    assert!(!*host.closed_receiver().borrow());
    assert!(files.iter().all(|p| p.exists()));
    let mut lines = BufReader::new(peer).lines();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), lines.next_line())
            .await
            .is_err()
    );
    drop(lease);
    f.finish().await;
}

#[tokio::test]
async fn delete_idle_closes_then_removes_native_sidecars_timings_and_registry() {
    let f = Fixture::new().await;
    let files = f.native_files();
    let (host, events, peer) = f.connect().await;
    let peer = idle_peer(peer, events);
    let result = bounded(delete_session(&f.service, f.id.clone())).await;
    assert_eq!(result.kind, ReplyKind::Empty, "{:?}", result.value);
    assert!(*host.closed_receiver().borrow());
    assert!(files.iter().all(|p| !p.exists()));
    assert!(f.service.registry.read().await.get(&f.id).is_none());
    assert!(f.service.registry.read().await.deletion(&f.id).is_none());
    assert!(f.service.sessions.read().await.is_empty());
    bounded(peer).await.unwrap();
    f.finish().await;
}

#[tokio::test]
async fn delete_unknown_is_not_found_without_touching_files() {
    let f = Fixture::new().await;
    let files = f.native_files();
    assert_eq!(
        delete_session(&f.service, uuid::Uuid::new_v4().to_string())
            .await
            .kind,
        ReplyKind::NotFound
    );
    assert!(files.iter().all(|p| p.exists()));
    f.finish().await;
}

async fn persist_plan(f: &Fixture) {
    let plan = crate::deletion::prepare(
        &f.root.join("sessions"),
        &f.id,
        &f.service.config.registry.with_extension("tool-timings"),
    )
    .unwrap();
    f.service
        .registry
        .write()
        .await
        .begin_deletion(&f.id, plan)
        .unwrap();
}
#[tokio::test]
async fn persisted_deleting_reload_blocks_open_fork_commands_and_timing_reads() {
    let f = Fixture::new().await;
    f.native_files();
    persist_plan(&f).await;
    let reloaded = Service::new(f.service.config.clone()).unwrap();
    assert_eq!(
        open_session(&reloaded, f.id.clone()).await.1["code"],
        "session_deleting"
    );
    assert_eq!(
        fork_session(&reloaded, f.id.clone(), ForkRequest::default())
            .await
            .value["code"],
        "session_deleting"
    );
    let cmd: ApiCommand = serde_json::from_value(json!({"type":"get_state"})).unwrap();
    assert_eq!(
        command(&reloaded, f.id.clone(), cmd).await.1["code"],
        "session_deleting"
    );
    assert_eq!(
        run_timings(&reloaded, f.id.clone(), RunTimingsQuery::default())
            .await
            .kind,
        ReplyKind::Conflict
    );
    assert_eq!(
        get_session(&reloaded, f.id.clone()).await.1["deleting"],
        true
    );
    assert_eq!(
        list_sessions(&reloaded, SessionListQuery::default()).await["sessions"][0]["deleting"],
        true
    );
    assert!(reloaded.sessions.read().await.is_empty());
    reloaded.shutdown().await;
    f.finish().await;
}

#[tokio::test]
async fn partial_execute_retry_uses_original_manifest_after_reload() {
    let f = Fixture::new().await;
    let files = f.native_files();
    persist_plan(&f).await;
    // Model a process interruption after primary removal. Re-preparing would
    // reject the now orphaned progress files, whereas exact-manifest retry works.
    std::fs::remove_file(f.history()).unwrap();
    let reloaded = Service::new(f.service.config.clone()).unwrap();
    let result = bounded(delete_session(&reloaded, f.id.clone())).await;
    assert_eq!(result.kind, ReplyKind::Empty, "{:?}", result.value);
    assert!(files.iter().all(|p| !p.exists()));
    assert!(reloaded.registry.read().await.get(&f.id).is_none());
    reloaded.shutdown().await;
    f.finish().await;
}

#[tokio::test]
async fn cancelled_delete_request_retains_close_and_cleanup_owner() {
    let f = Fixture::new().await;
    let files = f.native_files();
    let (host, events, peer) = f.connect().await;
    let mut lines = BufReader::new(peer).lines();
    let request = tokio::spawn({
        let state = f.service.clone();
        let id = f.id.clone();
        async move { delete_session(&state, id).await }
    });
    let frame: Value =
        serde_json::from_str(&bounded(lines.next_line()).await.unwrap().unwrap()).unwrap();
    assert_eq!(frame["type"], "get_state");
    request.abort();
    let _ = request.await;
    respond(
        &events,
        &frame,
        json!({"activeOperation":null,"queue":{"steering":[],"followUp":[]}}),
    );
    let frame: Value =
        serde_json::from_str(&bounded(lines.next_line()).await.unwrap().unwrap()).unwrap();
    assert_eq!(frame["type"], "get_history");
    respond(&events, &frame, json!({"openOperations":[]}));
    bounded(async {
        while f.service.registry.read().await.get(&f.id).is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert!(*host.closed_receiver().borrow());
    assert!(files.iter().all(|p| !p.exists()));
    f.finish().await;
}

#[tokio::test]
async fn pinned_and_tags_metadata_does_not_probe_or_close_active_host() {
    let f = Fixture::new().await;
    let (host, _events, peer) = f.connect().await;
    let _lease = host.try_run_lease().unwrap();
    let result = session_metadata(
        &f.service,
        f.id.clone(),
        MetadataRequest {
            pinned: Some(true),
            archived: None,
            tags: Some(vec!["review".into()]),
        },
    )
    .await;
    assert_eq!(result.0, ReplyKind::Success);
    assert_eq!(result.1["pinned"], true);
    assert_eq!(result.1["tags"], json!(["review"]));
    assert!(!*host.closed_receiver().borrow());
    let mut lines = BufReader::new(peer).lines();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), lines.next_line())
            .await
            .is_err()
    );
    f.finish().await;
}

#[tokio::test]
async fn unknown_idle_state_returns_fixed_unavailable_without_native_details() {
    let f = Fixture::new().await;
    let (host, events, peer) = f.connect().await;
    let request = tokio::spawn({
        let state = f.service.clone();
        let id = f.id.clone();
        async move { session_metadata(&state, id, metadata(Some(true))).await }
    });
    let mut lines = BufReader::new(peer).lines();
    let frame: Value =
        serde_json::from_str(&bounded(lines.next_line()).await.unwrap().unwrap()).unwrap();
    events.send(json!({"type":"response","id":frame["id"],"success":false,"error":"secret native path/token"})).unwrap();
    let result = bounded(request).await.unwrap();
    assert_eq!(result.0, ReplyKind::Unavailable);
    assert_eq!(
        result.1,
        json!({"error":"Session idle state could not be confirmed","code":"session_idle_unknown"})
    );
    assert!(!*host.closed_receiver().borrow());
    assert!(!f.service.registry.read().await.preferences(&f.id).archived);
    f.finish().await;
}

#[tokio::test]
async fn execute_failure_retains_exact_intent_and_blocks_new_native_writers() {
    let f = Fixture::new().await;
    f.native_files();
    persist_plan(&f).await;
    let before =
        serde_json::to_value(f.service.registry.read().await.deletion(&f.id).unwrap()).unwrap();
    // Replacement/new content must not refresh the plan or be removed.
    std::fs::write(f.history(), "replaced native file").unwrap();
    let result = bounded(delete_session(&f.service, f.id.clone())).await;
    assert_eq!(result.kind, ReplyKind::Conflict);
    assert!(f.history().exists());
    let after =
        serde_json::to_value(f.service.registry.read().await.deletion(&f.id).unwrap()).unwrap();
    assert_eq!(before, after);
    assert!(f.service.registry.read().await.get(&f.id).is_some());
    assert_eq!(
        open_session(&f.service, f.id.clone()).await.1["code"],
        "session_deleting"
    );
    f.finish().await;
}

#[tokio::test]
async fn external_lock_conflict_persists_no_intent_then_append_and_fresh_retry_succeeds() {
    use fs2::FileExt;
    use std::io::Write;
    let f = Fixture::new().await;
    let files = f.native_files();
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(PathBuf::from(format!("{}.lock", f.history().display())))
        .unwrap();
    FileExt::try_lock_exclusive(&lock).unwrap();
    let reply = bounded(delete_session(&f.service, f.id.clone())).await;
    assert_eq!(reply.kind, ReplyKind::Conflict);
    assert_eq!(reply.value["code"], "session_in_use");
    assert!(f.service.registry.read().await.deletion(&f.id).is_none());
    assert!(f.service.registry.read().await.get(&f.id).is_some());
    assert!(files.iter().all(|p| p.exists()));
    std::fs::OpenOptions::new()
        .append(true)
        .open(f.history())
        .unwrap()
        .write_all(b"external writer appended before releasing its lock\n")
        .unwrap();
    FileExt::unlock(&lock).unwrap();
    drop(lock);
    let reply = bounded(delete_session(&f.service, f.id.clone())).await;
    assert_eq!(reply.kind, ReplyKind::Empty, "{:?}", reply.value);
    assert!(files.iter().all(|p| !p.exists()));
    assert!(f.service.registry.read().await.get(&f.id).is_none());
    f.finish().await;
}

#[tokio::test]
async fn empty_missing_and_drifted_configured_roots_preserve_registry_and_timings() {
    // Never resolve HOME/config or invoke native: each root is an explicit fixture.
    for layout in ["empty", "missing", "drift"] {
        let f = Fixture::new().await;
        let files = f.native_files();
        let history = f.history();
        match layout {
            "empty" => {
                for path in &files[..4] {
                    std::fs::remove_file(path).unwrap();
                }
            }
            "missing" => {
                std::fs::remove_dir_all(f.root.join("sessions")).unwrap();
            }
            "drift" => {
                // Native had written to another root; the configured root is empty.
                std::fs::rename(f.root.join("sessions"), f.root.join("old-native-root")).unwrap();
                std::fs::create_dir(f.root.join("sessions")).unwrap();
            }
            _ => unreachable!(),
        }
        let timing_before: Vec<_> = files[4..]
            .iter()
            .map(|p| std::fs::read(p).unwrap())
            .collect();
        let reply = bounded(delete_session(&f.service, f.id.clone())).await;
        assert_eq!(
            reply.kind,
            ReplyKind::Conflict,
            "{layout}: {:?}",
            reply.value
        );
        assert_eq!(reply.value["code"], "deletion_history_missing");
        assert!(f.service.registry.read().await.get(&f.id).is_some());
        assert!(f.service.registry.read().await.deletion(&f.id).is_none());
        for (path, before) in files[4..].iter().zip(timing_before) {
            assert_eq!(std::fs::read(path).unwrap(), before);
        }
        if layout == "missing" {
            assert!(!f.root.join("sessions").exists());
        }
        if layout == "drift" {
            assert!(f
                .root
                .join("old-native-root")
                .join(history.file_name().unwrap())
                .exists());
        }
        f.finish().await;
    }
}

#[tokio::test]
async fn persisted_partial_retry_rejects_changed_survivor_without_replacing_manifest() {
    let f = Fixture::new().await;
    let files = f.native_files();
    persist_plan(&f).await;
    let before =
        serde_json::to_value(f.service.registry.read().await.deletion(&f.id).unwrap()).unwrap();
    std::fs::remove_file(f.history()).unwrap();
    std::fs::write(&files[2], "changed progress after partial delete").unwrap();
    let reloaded = Service::new(f.service.config.clone()).unwrap();
    let result = bounded(delete_session(&reloaded, f.id.clone())).await;
    assert_eq!(result.kind, ReplyKind::Conflict);
    assert_eq!(result.value["code"], "deletion_identity_changed");
    let after =
        serde_json::to_value(reloaded.registry.read().await.deletion(&f.id).unwrap()).unwrap();
    assert_eq!(before, after);
    assert!(files[1..].iter().all(|p| p.exists()));
    assert!(reloaded.registry.read().await.get(&f.id).is_some());
    reloaded.shutdown().await;
    f.finish().await;
}

#[tokio::test]
async fn invalid_archive_metadata_never_probes_or_closes_host() {
    for tags in [
        vec!["x".repeat(33)],
        (0..13).map(|n| format!("tag-{n}")).collect(),
    ] {
        let f = Fixture::new().await;
        let (host, _events, _peer) = f.connect().await;
        let mut request = metadata(Some(true));
        request.tags = Some(tags);
        let result = bounded(session_metadata(&f.service, f.id.clone(), request)).await;
        assert_eq!(result.0, ReplyKind::InvalidInput);
        assert_eq!(result.1["code"], "invalid_session_tags");
        assert!(!*host.closed_receiver().borrow());
        assert!(!f.service.registry.read().await.preferences(&f.id).archived);
        assert!(Arc::ptr_eq(
            &host,
            &f.service.live_session(&f.id).await.unwrap()
        ));
        f.finish().await;
    }
}

#[tokio::test]
async fn retained_retirement_owners_are_bounded_without_mutation() {
    let f = Fixture::new().await;
    let permit = f
        .service
        .retirement_workers
        .clone()
        .acquire_many_owned(16)
        .await
        .unwrap();
    let archive = bounded(session_metadata(
        &f.service,
        f.id.clone(),
        metadata(Some(true)),
    ))
    .await;
    assert_eq!(archive.1["code"], "session_retirement_capacity");
    let bulk = bounded(bulk_session_metadata(
        &f.service,
        BulkMetadataRequest {
            session_ids: vec![f.id.clone()],
            patch: metadata(Some(true)),
        },
    ))
    .await;
    assert_eq!(bulk.0, ReplyKind::Conflict);
    assert_eq!(bulk.1["code"], "session_retirement_capacity");
    let delete = bounded(delete_session(&f.service, f.id.clone())).await;
    assert_eq!(delete.value["code"], "session_retirement_capacity");
    assert!(f.service.registry.read().await.get(&f.id).is_some());
    assert!(f.service.registry.read().await.deletion(&f.id).is_none());
    assert!(!f.service.registry.read().await.preferences(&f.id).archived);
    drop(permit);
    let restored = bounded(session_metadata(
        &f.service,
        f.id.clone(),
        metadata(Some(false)),
    ))
    .await;
    assert_eq!(restored.0, ReplyKind::Success);
    f.finish().await;
}

#[tokio::test]
async fn stalled_retirement_does_not_block_other_session_control_commands() {
    let retiring = Fixture::new().await;
    let other = Fixture::new().await;
    let (_, retirement_events, retirement_peer) = retiring.connect().await;
    let (other_host, other_events, other_peer) = other.connect().await;
    let other_entry = other
        .service
        .registry
        .read()
        .await
        .get(&other.id)
        .unwrap()
        .clone();
    retiring
        .service
        .registry
        .write()
        .await
        .upsert(other_entry)
        .unwrap();
    retiring
        .service
        .sessions
        .write()
        .await
        .insert(other.id.clone(), other_host);
    let archive = tokio::spawn({
        let service = retiring.service.clone();
        let id = retiring.id.clone();
        async move { session_metadata(&service, id, metadata(Some(true))).await }
    });
    let mut retirement_lines = BufReader::new(retirement_peer).lines();
    let probe: Value = serde_json::from_str(
        &bounded(retirement_lines.next_line())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(probe["type"], "get_state");
    // Leave A's idle probe unanswered while B's stop/dialog responses pass.
    let mut other_lines = BufReader::new(other_peer).lines();
    for kind in ["abort", "ui_dialog_response"] {
        let request = tokio::spawn({
            let service = retiring.service.clone();
            let id = other.id.clone();
            async move {
                let command_value = serde_json::from_value(
                    json!({"type":kind,"dialogId":"fixture-dialog","value":"fixture"}),
                )
                .unwrap();
                command(&service, id, command_value).await
            }
        });
        let frame: Value =
            serde_json::from_str(&bounded(other_lines.next_line()).await.unwrap().unwrap())
                .unwrap();
        assert_eq!(frame["type"], kind);
        respond(&other_events, &frame, json!({}));
        assert_eq!(bounded(request).await.unwrap().0, ReplyKind::Success);
        assert!(!archive.is_finished());
    }
    respond(
        &retirement_events,
        &probe,
        json!({"activeOperation":null,"queue":{"steering":[],"followUp":[]}}),
    );
    let probe: Value = serde_json::from_str(
        &bounded(retirement_lines.next_line())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(probe["type"], "get_history");
    respond(&retirement_events, &probe, json!({"openOperations":[]}));
    assert_eq!(bounded(archive).await.unwrap().0, ReplyKind::Success);
    retiring.finish().await;
    other.finish().await;
}
