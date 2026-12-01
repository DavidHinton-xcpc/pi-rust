//! The listener owns accepted HTTP connection tasks through bounded drain.
use axum::{body::Body, http::Request, serve::Listener, Router};
use hyper::{server::conn::http1, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::{
    io,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinSet,
};
use tower::ServiceExt;

const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) async fn serve_http(
    mut listener: TcpListener,
    router: Router,
    shutdown: watch::Receiver<bool>,
    grace: Duration,
) -> io::Result<()> {
    let mut connections = JoinSet::new();
    let mut accept_stop = shutdown.clone();
    loop {
        tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut accept_stop) => break,
            _ = connections.join_next(), if !connections.is_empty() => {}
            (io, _) = Listener::accept(&mut listener) => {
                connections.spawn(serve_connection(io, router.clone(), shutdown.clone()));
            }
        }
    }
    drop(listener);
    if tokio::time::timeout(grace, async {
        while connections.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        connections.shutdown().await;
    }
    Ok(())
}

async fn serve_connection(io: TcpStream, router: Router, mut shutdown: watch::Receiver<bool>) {
    let request_started = AtomicBool::new(false);
    let service = service_fn(|request: Request<_>| {
        request_started.store(true, Ordering::Relaxed);
        router.clone().oneshot(request.map(Body::new))
    });
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_READ_TIMEOUT)
        .serve_connection(TokioIo::new(io), service)
        .with_upgrades();
    tokio::pin!(connection);
    tokio::select! {
        biased;
        _ = wait_for_shutdown(&mut shutdown) => {
            // Hyper starts in a busy state even before it has read the first
            // request. Only let a connection drain if it has dispatched work.
            if request_started.load(Ordering::Relaxed) {
                connection.as_mut().graceful_shutdown();
                let _ = connection.await;
            }
        }
        _ = &mut connection => {}
    }
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|stopping| *stopping).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    async fn connected_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (accepted, client) = tokio::join!(
            listener.accept(),
            TcpStream::connect(listener.local_addr().unwrap())
        );
        (accepted.unwrap().0, client.unwrap())
    }

    async fn incomplete_request_times_out(prefix: &[u8]) {
        let (io, mut client) = connected_pair().await;
        client.write_all(prefix).await.unwrap();
        let (_shutdown, receiver) = watch::channel(false);
        let connection = serve_connection(io, Router::new(), receiver);
        tokio::pin!(connection);
        assert!(futures_util::poll!(&mut connection).is_pending());

        tokio::time::timeout(Duration::from_secs(31), &mut connection)
            .await
            .expect("request header deadline did not close the connection");
    }

    #[tokio::test(start_paused = true)]
    async fn accepted_connection_times_out_before_any_request_bytes_arrive() {
        incomplete_request_times_out(b"").await;
    }

    #[tokio::test(start_paused = true)]
    async fn accepted_connection_times_out_before_incomplete_headers_finish() {
        incomplete_request_times_out(b"GET / HTTP/1.1\r\nHost:").await;
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_closes_a_connection_without_a_complete_first_request() {
        let (io, mut client) = connected_pair().await;
        client.write_all(b"GET / HTTP/1.1\r\nHost:").await.unwrap();
        let (shutdown, receiver) = watch::channel(false);
        let connection = serve_connection(io, Router::new(), receiver);
        tokio::pin!(connection);
        assert!(futures_util::poll!(&mut connection).is_pending());

        shutdown.send_replace(true);
        assert!(futures_util::poll!(&mut connection).is_ready());
    }
}
