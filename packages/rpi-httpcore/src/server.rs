use crate::{access::Admission, security::Security};
use axum::{middleware::from_fn_with_state, Router};
use rpi_extcore::service::{BackendConfig, Service};
use rpi_node_core::NodeDiscoveryDocument;
use std::{io::Write, net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::watch;

mod auth;
mod children;
mod delegations;
mod events;
mod listener;
mod middleware;
mod projects;
mod response;
mod sessions;
#[cfg(test)]
mod shutdown_tests;
mod system;

use auth::{allowed_hosts, configured_password};
use listener::serve_http;
use middleware::{admit_owner, image_cache_control, touch_session_activity};
use response::HttpReply;

const HTTP_SHUTDOWN_GRACE: Duration = Duration::from_secs(8);

#[derive(Clone)]
struct AppState {
    backend: Arc<Service>,
    security: Arc<Security>,
    admission: Admission,
    shutdown: watch::Receiver<bool>,
    service_name: &'static str,
    service_version: Option<&'static str>,
    /// Mirrors the configured idle timeout so clients can keep a session alive
    /// instead of discovering the retirement through a 404.
    session_idle_timeout_seconds: Option<u64>,
    /// Whether the service asks a model for session names. Reported so a page
    /// can explain the behaviour without guessing from the build number.
    auto_name: bool,
}
pub struct Listening {
    pub address: SocketAddr,
    pub hosts: Vec<String>,
    pub password_enabled: bool,
}
pub async fn run(
    config: crate::config::AppConfig,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    serve_headless_until(
        config,
        |info| println!("rpi HTTP API listening on {}", info.address),
        async {
            let _ = tokio::signal::ctrl_c().await;
        },
    )
    .await
}

/// Serve the API independently of any frontend or plugin lifecycle.
pub async fn serve_headless_until(
    config: crate::config::AppConfig,
    on_listen: impl FnOnce(Listening),
    stop: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    serve_until(config, Router::new(), on_listen, stop).await
}

pub async fn serve_until(
    config: crate::config::AppConfig,
    frontend: Router,
    on_listen: impl FnOnce(Listening),
    stop: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    serve_until_with_host_area(config, frontend, on_listen, stop, None).await
}

pub async fn serve_until_with_host_area(
    config: crate::config::AppConfig,
    frontend: Router,
    on_listen: impl FnOnce(Listening),
    stop: impl std::future::Future<Output = ()> + Send + 'static,
    area: Option<&str>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    serve_with_native(config, frontend, on_listen, stop, area, None).await
}

pub async fn serve_until_with_local_host_socket(
    config: crate::config::AppConfig,
    frontend: Router,
    on_listen: impl FnOnce(Listening),
    stop: impl std::future::Future<Output = ()> + Send + 'static,
    socket: std::path::PathBuf,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    serve_with_native(config, frontend, on_listen, stop, None, Some(socket)).await
}

async fn serve_with_native(
    mut config: crate::config::AppConfig,
    frontend: Router,
    on_listen: impl FnOnce(Listening),
    stop: impl std::future::Future<Output = ()> + Send + 'static,
    area: Option<&str>,
    socket: Option<std::path::PathBuf>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let admission = Admission::new(config.admission_limit).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "HTTP admission limit must be a positive number",
        )
    })?;
    let requested = SocketAddr::new(config.bind.parse()?, config.port);
    let listener = tokio::net::TcpListener::bind(requested)
        .await
        .map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!("cannot listen on {requested}: {error}"),
            )
        })?;
    let address = listener.local_addr()?;
    config.port = address.port();
    let backend_config = BackendConfig {
        project: config.project.clone(),
        projects: config.projects.clone(),
        projects_root: config.projects_root.clone(),
        rpi_bin: config.rpi_bin.clone(),
        session_dir: config.session_dir.clone(),
        registry: config.registry.clone(),
        auto_names: config.auto_name,
        ..BackendConfig::default()
    };
    let prepare_backend = async {
        let backend = match socket {
            Some(socket) => Service::with_local_host_socket(backend_config, socket).await?,
            None => Service::new(backend_config)?,
        };
        if let Some(area) = area {
            backend
                .attach_host_area(area)
                .await
                .map_err(std::io::Error::other)?;
        }
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(backend)
    };
    tokio::pin!(stop);
    // The native owner retains process cleanup when its startup wait is
    // dropped. Observe stop before announcing a listening service.
    let backend = tokio::select! {
        biased;
        _ = &mut stop => return Ok(()),
        prepared = prepare_backend => prepared?,
    };
    let hosts = allowed_hosts(&config);
    let password = configured_password(&config);
    let security = Arc::new(Security::new(hosts.clone(), password.as_deref()));
    let (shutdown, receiver) = watch::channel(false);
    let state = AppState {
        backend,
        security: security.clone(),
        admission,
        shutdown: receiver,
        service_name: config.service_name,
        service_version: config.service_version,
        session_idle_timeout_seconds: config.session_timeout_seconds.filter(|s| *s > 0),
        auto_name: config.auto_name,
    };
    let router = routes(state.clone())
        .merge(frontend)
        .layer(from_fn_with_state(security, crate::security::guard))
        .layer(axum::middleware::from_fn(image_cache_control));
    on_listen(Listening {
        address,
        hosts,
        password_enabled: state.security.enabled(),
    });
    if let Err(error) = std::io::Write::flush(&mut std::io::stdout()) {
        state.backend.shutdown().await;
        return Err(error.into());
    }
    // Warm the cached native version before serving capabilities requests.
    tokio::spawn({
        let backend = state.backend.clone();
        async move {
            let _ = backend.host_version().await;
        }
    });
    let idle_reaper = state.session_idle_timeout_seconds.map(|seconds| {
        state
            .backend
            .spawn_idle_reaper(Duration::from_secs(seconds))
    });
    let mut serving = Box::pin(serve_http(
        listener,
        router,
        state.shutdown.clone(),
        HTTP_SHUTDOWN_GRACE,
    ));
    let result = tokio::select! {
        result = &mut serving => {
            state.backend.shutdown().await;
            result
        }
        _ = stop => {
            let _ = writeln!(std::io::stdout(), "  Status      Stopping...");
            graceful_stop(&state, &shutdown, serving, HTTP_SHUTDOWN_GRACE).await
        }
    };
    if let Some(reaper) = idle_reaper {
        reaper.abort();
        let _ = reaper.await;
    }
    result?;
    let _ = writeln!(std::io::stdout(), "  Status      Stopped");
    Ok(())
}

async fn graceful_stop(
    state: &AppState,
    shutdown: &watch::Sender<bool>,
    serving: impl std::future::Future<Output = std::io::Result<()>>,
    grace: Duration,
) -> std::io::Result<()> {
    state.admission.begin_drain().await;
    shutdown.send_replace(true);
    let deadline = tokio::time::Instant::now() + grace;
    // Keep polling the listener through transport cleanup while the backend
    // drains admitted operations. The HTTP deadline cannot cancel native cleanup.
    let ((), transport) = tokio::join!(
        async {
            let _ = tokio::time::timeout_at(deadline, state.admission.wait_drained()).await;
            state.backend.shutdown().await;
        },
        serving,
    );
    transport
}

/// Build only the API routes around an existing shared service.
/// The port must be the actual listener port when validating Host headers.
pub fn router(
    backend: Arc<Service>,
    config: &crate::config::AppConfig,
    shutdown: watch::Receiver<bool>,
) -> Router {
    rpi_routes(backend, config, shutdown)
}

/// Build the standard rpi API router without a frontend. This named adapter
/// can be merged with a caller-owned transport router while the legacy
/// `router` entry point remains unchanged.
pub fn rpi_routes(
    backend: Arc<Service>,
    config: &crate::config::AppConfig,
    shutdown: watch::Receiver<bool>,
) -> Router {
    secured_routes(app_state(backend, config, shutdown), None)
}

/// Build the standard API router and the node discovery document in one
/// security composition. The well-known route is subject to the same
/// Host/Origin policy as the API, while discovery itself does not grant API
/// authentication.
pub fn rpi_routes_with_node_discovery(
    backend: Arc<Service>,
    config: &crate::config::AppConfig,
    shutdown: watch::Receiver<bool>,
    document: NodeDiscoveryDocument,
) -> Router {
    secured_routes(app_state(backend, config, shutdown), Some(document))
}

fn app_state(
    backend: Arc<Service>,
    config: &crate::config::AppConfig,
    shutdown: watch::Receiver<bool>,
) -> AppState {
    let security = Arc::new(Security::new(
        allowed_hosts(config),
        configured_password(config).as_deref(),
    ));
    AppState {
        backend,
        security,
        admission: Admission::new(config.admission_limit)
            .expect("the configured HTTP admission limit must be non-zero"),
        shutdown,
        service_name: config.service_name,
        service_version: config.service_version,
        session_idle_timeout_seconds: config.session_timeout_seconds.filter(|s| *s > 0),
        auto_name: config.auto_name,
    }
}

fn secured_routes(state: AppState, document: Option<NodeDiscoveryDocument>) -> Router {
    let security = state.security.clone();
    let routes = routes(state);
    let routes = match document {
        Some(document) => routes.merge(crate::node::node_discovery_router(document)),
        None => routes,
    };
    routes
        .layer(from_fn_with_state(security, crate::security::guard))
        // Outside the guard so authentication and extractor failures are not cached either.
        .layer(axum::middleware::from_fn(image_cache_control))
}

fn routes(state: AppState) -> Router {
    Router::new()
        .merge(system::routes())
        .merge(projects::routes())
        .merge(auth::routes())
        .merge(sessions::routes())
        .merge(children::routes())
        .merge(delegations::routes())
        .merge(events::routes())
        .layer(from_fn_with_state(state.clone(), admit_owner))
        .layer(from_fn_with_state(state.clone(), touch_session_activity))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::{
        children::{child_snapshot_event, child_update_event},
        events::{authorized_events, event_stream},
        response::{optional_json, typed_reply},
    };
    use crate::security::Security;
    use axum::{
        http::StatusCode,
        response::{sse::Sse, IntoResponse},
    };
    use futures_util::{stream, StreamExt};
    use rpi_extcore::{
        host::BufferedEvent,
        reply::ReplyKind,
        service::{self, tool_program_live::ChildStreamItem, CreateSessionRequest, ForkRequest},
    };
    use serde_json::{json, Value};
    use std::{convert::Infallible, sync::Arc};
    use tokio::sync::broadcast;

    #[tokio::test]
    async fn an_admitted_request_cannot_skip_core_shutdown_when_http_grace_expires() {
        let config = crate::config::AppConfig::default();
        let backend = service::Service::new(service::BackendConfig {
            project: config.project.clone(),
            registry: std::env::temp_dir()
                .join(format!("rpi-http-drain-{}.json", uuid::Uuid::new_v4())),
            ..service::BackendConfig::default()
        })
        .unwrap();
        let (shutdown, receiver) = tokio::sync::watch::channel(false);
        let state = super::app_state(backend.clone(), &config, receiver);
        let _request = state.admission.try_admit().await.unwrap();

        super::graceful_stop(
            &state,
            &shutdown,
            std::future::ready(Ok(())),
            std::time::Duration::ZERO,
        )
        .await
        .unwrap();

        assert!(*state.shutdown.borrow());
        assert!(!state.admission.is_accepting());
        let (kind, reply) = service::open_session(&backend, "no-such-session".into()).await;
        assert_eq!(kind, ReplyKind::Unavailable, "{reply}");
        assert_eq!(reply["error"], "service shutting down");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn http_grace_expiry_does_not_interrupt_native_cleanup() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!("rpi-http-stop-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let executable = root.join("native");
        std::fs::write(
            &executable,
            r#"#!/bin/sh
printf '%s\n' '{"type":"ready","protocol":"rpi"}'
while IFS= read -r line; do
    case "$line" in
        *'"type":"stop"'*)
            while [ ! -e release ]; do sleep 0.02; done
            printf 'finished\n' > stopped
            exit 0
            ;;
    esac
done
"#,
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let backend = service::Service::new(service::BackendConfig {
            project: root.clone(),
            registry: root.join("registry.json"),
            rpi_bin: executable,
            session_dir: Some(root.join("sessions")),
            ..service::BackendConfig::default()
        })
        .unwrap();
        let (kind, reply) =
            service::create_session(&backend, CreateSessionRequest::default()).await;
        assert_eq!(kind, ReplyKind::Created, "{reply}");
        let id = reply["sessionId"].as_str().unwrap();
        let host = backend.live_session(id).await.unwrap();
        let (shutdown, receiver) = tokio::sync::watch::channel(false);
        let state = super::app_state(
            backend.clone(),
            &crate::config::AppConfig::default(),
            receiver,
        );
        let release = root.join("release");
        let serving = async {
            std::fs::write(&release, "")?;
            Ok(())
        };
        super::graceful_stop(&state, &shutdown, serving, std::time::Duration::ZERO)
            .await
            .unwrap();

        let marker = std::fs::read_to_string(root.join("stopped"));
        let status = host.snapshot().await.status;
        // Ensure the fixture is reaped even if graceful stop regresses.
        std::fs::write(release, "").unwrap();
        backend.shutdown().await;
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(marker.unwrap(), "finished\n");
        assert_eq!(status, "closed");
    }

    #[tokio::test]
    async fn child_sse_preserves_independent_snapshot_boundary_and_typed_updates() {
        use service::{
            tool_program_live::ChildResyncReason, tool_program_snapshot::ReplayDisposition,
        };
        let snapshot: service::ChildSnapshot = serde_json::from_value(json!({
            "sessionId":"session","lane":"main","page":{"leafId":null,"children":[],
            "nextCursor":null,"scanExhausted":true},"phases":[],"observations":[],
            "startSeq":3,"lastSeq":7,"events":[],"resyncRequired":false
        }))
        .unwrap();
        let child = "tpchild-11111111-1111-4111-8111-111111111111";
        let event = serde_json::from_value(json!({"type":"tool_program_child_begin", "schemaVersion":1,
            "sourceSessionId":"session","lane":"main","entryId":child,"parentEntryId":null,
            "seq":100,"customType":"rpi.tool_program.child_begin.v1","data":{"version":1,
            "childId":child,"origin":{"runId":"run","assistantEntryId":"assistant","toolIndex":0},
            "rootCallId":"call","rootToolName":"program","toolName":"read","ordinal":0,"parentChildId":null}
        })).unwrap();
        let update = ChildStreamItem::Update {
            seq: 8,
            event: Box::new(event),
            observation: None,
            disposition: ReplayDisposition::Applied,
        };
        let resync = ChildStreamItem::ResyncRequired {
            seq: 9,
            reason: ChildResyncReason::Lagged,
        };
        let frames = vec![
            child_snapshot_event(&snapshot).unwrap(),
            child_update_event(&update).unwrap(),
            child_update_event(&resync).unwrap(),
        ];
        let response =
            Sse::new(stream::iter(frames.into_iter().map(Ok::<_, Infallible>))).into_response();
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        let bytes = axum::body::to_bytes(response.into_body(), 32768)
            .await
            .unwrap();
        let text = std::str::from_utf8(&bytes).unwrap();
        let frames: Vec<_> = text.trim_end().split("\n\n").collect();
        assert_eq!(frames.len(), 3);
        for (frame, name, seq, expected) in [
            (
                frames[0],
                "tool_program_child_snapshot",
                7,
                serde_json::to_value(&snapshot).unwrap(),
            ),
            (
                frames[1],
                "tool_program_child_update",
                8,
                serde_json::to_value(&update).unwrap(),
            ),
            (
                frames[2],
                "resync_required",
                9,
                serde_json::to_value(&resync).unwrap(),
            ),
        ] {
            assert!(frame.lines().any(|line| line == format!("event: {name}")));
            assert!(frame.lines().any(|line| line == format!("id: {seq}")));
            let data = frame
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .unwrap();
            assert_eq!(serde_json::from_str::<Value>(data).unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn typed_child_results_preserve_json_and_existing_status_mapping() {
        use service::tool_program_queries::ChildPage;

        let page = ChildPage {
            leaf_id: Some("leaf".into()),
            children: vec![],
            next_cursor: None,
            scan_exhausted: true,
        };
        let expected = serde_json::to_value(&page).unwrap();
        let response = typed_reply(Ok(page)).into_response();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "application/json");
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), expected);

        for (kind, status) in [
            (ReplyKind::InvalidInput, 400),
            (ReplyKind::NotFound, 404),
            (ReplyKind::Conflict, 409),
            (ReplyKind::LimitExceeded, 413),
            (ReplyKind::Unsupported, 501),
            (ReplyKind::HostUnavailable, 502),
            (ReplyKind::Timeout, 504),
        ] {
            let value = json!({"error":"neutral core error","code":"test_code"});
            let response = typed_reply::<ChildPage>(Err((kind, value.clone()))).into_response();
            assert_eq!(response.status().as_u16(), status);
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), value);
        }
    }

    #[test]
    fn optional_creation_bodies_reject_invalid_json_and_types() {
        assert!(optional_json::<CreateSessionRequest>(b"").is_ok());
        assert!(optional_json::<CreateSessionRequest>(br#"{"projectId":"project-a"}"#).is_ok());
        for body in [b"{".as_slice(), b"null", br#"{"projectId":42}"#] {
            assert_eq!(
                optional_json::<CreateSessionRequest>(body).unwrap_err().0,
                StatusCode::BAD_REQUEST
            );
        }
        assert!(optional_json::<ForkRequest>(b"").is_ok());
        assert!(optional_json::<ForkRequest>(br#"{"entryId":42}"#).is_err());
    }

    #[tokio::test]
    async fn standalone_listener_reports_invalid_admission_configuration() {
        let config = crate::config::AppConfig {
            port: 0,
            admission_limit: 0,
            rpi_bin: std::env::temp_dir().join(format!("unused-native-{}", uuid::Uuid::new_v4())),
            registry: std::env::temp_dir()
                .join(format!("unused-registry-{}.json", uuid::Uuid::new_v4())),
            ..Default::default()
        };
        let error = super::serve_until(
            config,
            axum::Router::new(),
            |_| panic!("invalid admission configuration reached on_listen"),
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::InvalidInput
        );
    }

    #[tokio::test]
    async fn live_events_do_not_duplicate_replay_or_the_snapshot_cursor() {
        for replay in [
            vec![],
            vec![BufferedEvent {
                seq: 5,
                value: json!({"type":"agent_start"}),
            }],
        ] {
            let (sender, receiver) = broadcast::channel(8);
            for seq in [4, 5, 6] {
                sender
                    .send(BufferedEvent {
                        seq,
                        value: json!({"type":"agent_start"}),
                    })
                    .unwrap();
            }
            drop(sender);
            let has_replay = !replay.is_empty();
            let stream = event_stream(
                json!({"type":"ready"}),
                replay,
                receiver,
                false,
                Some(5),
                false,
                tokio::sync::watch::channel(false).1,
            );
            let body = axum::body::to_bytes(Sse::new(stream).into_response().into_body(), 4096)
                .await
                .unwrap();
            let text = String::from_utf8(body.to_vec()).unwrap();
            assert!(!text.contains("id: 4\n"));
            assert_eq!(text.matches("id: 5\n").count(), usize::from(has_replay));
            assert_eq!(text.matches("id: 6\n").count(), 1);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_cancels_native_area_startup_before_listening() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        let root = std::env::temp_dir().join(format!("rpi-http-startup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let executable = root.join("native");
        std::fs::write(
            &executable,
            "#!/bin/sh\nprintf '%s\\n' \"$$\" > started\nexec sleep 60\n",
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config = crate::config::AppConfig {
            project: root.clone(),
            registry: root.join("registry.json"),
            rpi_bin: executable,
            port: 0,
            ..Default::default()
        };
        let (stop, stop_requested) = tokio::sync::oneshot::channel();
        let announced = Arc::new(AtomicBool::new(false));
        let announcement = announced.clone();
        let mut server = tokio::spawn(super::serve_until_with_host_area(
            config,
            axum::Router::new(),
            move |_| announcement.store(true, Ordering::Release),
            async move {
                let _ = stop_requested.await;
            },
            Some("fixture"),
        ));
        let pid = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(pid) = std::fs::read_to_string(root.join("started")) {
                    if let Ok(pid) = pid.trim().parse::<u32>() {
                        break pid.to_string();
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("fixture native attachment did not start");
        stop.send(()).unwrap();
        let exited = tokio::time::timeout(Duration::from_secs(1), &mut server).await;
        if exited.is_err() {
            server.abort();
            let _ = server.await;
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let signal = std::process::Command::new("kill")
                    .args(["-0", &pid])
                    .output()
                    .unwrap();
                if !signal.status.success() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("startup child outlived the server");
        std::fs::remove_dir_all(root).unwrap();

        exited
            .expect("server ignored stop while waiting for native ready")
            .unwrap()
            .unwrap();
        assert!(!announced.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn public_event_streams_remain_open_without_password_authentication() {
        let security = Arc::new(Security::new(["example.test".into()], None));
        let (sender, receiver) = broadcast::channel(8);
        let stream = authorized_events(
            event_stream(
                json!({"type":"ready"}),
                vec![],
                receiver,
                false,
                None,
                false,
                tokio::sync::watch::channel(false).1,
            ),
            &security,
            None,
        );
        futures_util::pin_mut!(stream);
        assert!(stream.next().await.is_some());
        sender
            .send(BufferedEvent {
                seq: 1,
                value: json!({"type":"message_end"}),
            })
            .unwrap();
        assert!(stream.next().await.is_some());
    }

    #[tokio::test]
    async fn logout_revokes_an_already_open_event_stream() {
        let security = Arc::new(Security::new(["example.test".into()], Some("secret")));
        let token = security.login("secret").await.unwrap();
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            format!("rpi_web_session={token}").parse().unwrap(),
        );
        let lease = security.lease_for(&headers).await.unwrap();
        let (sender, receiver) = broadcast::channel(8);
        let stream = authorized_events(
            event_stream(
                json!({"type":"ready"}),
                vec![],
                receiver,
                false,
                None,
                false,
                tokio::sync::watch::channel(false).1,
            ),
            &security,
            Some(axum::extract::Extension(lease)),
        );
        futures_util::pin_mut!(stream);
        assert!(stream.next().await.is_some());
        security.logout(&headers).await;
        sender
            .send(BufferedEvent {
                seq: 1,
                value: json!({"type":"message_end","message":"private"}),
            })
            .unwrap();
        assert!(stream.next().await.is_none());
    }
}
