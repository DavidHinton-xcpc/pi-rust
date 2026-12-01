//! The listener owns accepted HTTP connection tasks through bounded drain.
use axum::{body::Body, http::Request, serve::Listener, Router};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder,
    service::TowerToHyperService,
};
use std::{io, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinSet,
};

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
    let builder = Builder::new(TokioExecutor::new());
    let service = tower::ServiceBuilder::new()
        .map_request(|request: Request<_>| request.map(Body::new))
        .service(router);
    let connection =
        builder.serve_connection_with_upgrades(TokioIo::new(io), TowerToHyperService::new(service));
    tokio::pin!(connection);
    tokio::select! {
        _ = &mut connection => {}
        _ = wait_for_shutdown(&mut shutdown) => {
            connection.as_mut().graceful_shutdown();
            let _ = connection.await;
        }
    }
}

async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|stopping| *stopping).await;
}
