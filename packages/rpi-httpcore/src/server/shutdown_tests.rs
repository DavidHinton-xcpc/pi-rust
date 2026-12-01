use super::*;
use axum::{body::Body, response::Response, routing::get};
use futures_util::{stream, StreamExt};
use std::convert::Infallible;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{oneshot, Notify},
};

struct DropNotice(Arc<Notify>);

impl Drop for DropNotice {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

async fn verify_http_drain(streaming: bool, finish_in_grace: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let started = Arc::new(Notify::new());
    let dropped = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let route = {
        let started = started.clone();
        let dropped = dropped.clone();
        let release = release.clone();
        move || {
            let started = started.clone();
            let dropped = dropped.clone();
            let release = release.clone();
            async move {
                let pending = async move {
                    let _notice = DropNotice(dropped);
                    started.notify_one();
                    release.notified().await;
                    Ok::<_, Infallible>(axum::body::Bytes::from_static(b"suffix"))
                };
                if streaming {
                    let prefix = stream::once(async {
                        Ok::<_, Infallible>(axum::body::Bytes::from_static(b"prefix"))
                    });
                    Response::new(Body::from_stream(prefix.chain(stream::once(pending))))
                } else {
                    pending.await.unwrap();
                    Response::new(Body::empty())
                }
            }
        }
    };
    let router = Router::new().route("/", get(route));
    let config = crate::config::AppConfig::default();
    let core = Service::new(BackendConfig {
        registry: std::env::temp_dir()
            .join(format!("rpi-http-drain-{}.json", uuid::Uuid::new_v4())),
        ..BackendConfig::default()
    })
    .unwrap();
    let (shutdown, receiver) = watch::channel(false);
    let state = app_state(core, &config, receiver.clone());
    let mut observed_shutdown = receiver.clone();
    let (stop, stopping) = oneshot::channel();
    let server = tokio::spawn(async move {
        let grace = if finish_in_grace {
            Duration::from_secs(2)
        } else {
            Duration::from_millis(10)
        };
        let mut serving = Box::pin(serve_http(listener, router, receiver, grace));
        tokio::select! {
            result = &mut serving => panic!("listener exited before stop: {result:?}"),
            _ = stopping => graceful_stop(&state, &shutdown, serving, grace).await.unwrap(),
        }
    });
    let mut client = TcpStream::connect(address).await.unwrap();
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    stop.send(()).unwrap();
    if finish_in_grace {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            observed_shutdown.wait_for(|stopping| *stopping),
        )
        .await
        .unwrap()
        .unwrap();
        release.notify_one();
    }
    tokio::time::timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap();

    let finished = dropped.notified();
    tokio::pin!(finished);
    let released_at_return = futures_util::poll!(&mut finished).is_ready();
    release.notify_one();
    assert!(released_at_return, "owned HTTP work outlived the listener");
    if finish_in_grace {
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), client.read_to_end(&mut response))
            .await
            .unwrap()
            .unwrap();
        let response = String::from_utf8(response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("prefix") && response.contains("suffix"));
    }
}

#[tokio::test]
async fn deadline_releases_pending_http_handlers() {
    verify_http_drain(false, false).await;
}

#[tokio::test]
async fn deadline_releases_pending_http_response_bodies() {
    verify_http_drain(true, false).await;
}

#[tokio::test]
async fn a_response_can_finish_during_the_http_grace() {
    verify_http_drain(true, true).await;
}

#[tokio::test]
async fn standalone_listener_preserves_websocket_upgrades() {
    use axum::extract::ws::{Message, WebSocketUpgrade};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new().route(
        "/socket",
        get(|upgrade: WebSocketUpgrade| async move {
            upgrade.on_upgrade(|mut socket| async move {
                let _ = socket.send(Message::Text("connected".into())).await;
            })
        }),
    );
    let (shutdown, receiver) = watch::channel(false);
    let server = tokio::spawn(serve_http(
        listener,
        router,
        receiver,
        Duration::from_secs(1),
    ));
    let (mut socket, _) = tokio::time::timeout(
        Duration::from_secs(2),
        tokio_tungstenite::connect_async(format!("ws://{address}/socket")),
    )
    .await
    .unwrap()
    .unwrap();
    let message = tokio::time::timeout(Duration::from_secs(2), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(message.into_text().unwrap(), "connected");
    shutdown.send_replace(true);
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
