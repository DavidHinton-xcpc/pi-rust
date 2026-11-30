use super::AppState;
use crate::security::Security;
use axum::{
    extract::{Json, Path, Query, State},
    http::StatusCode,
    response::{sse::Event, IntoResponse, Sse},
};
use futures_util::{future::Either, stream, Stream, StreamExt};
use rpi_extcore::{events::StreamItem, host::BufferedEvent};
use serde_json::{json, Value};
use std::{convert::Infallible, future::Future, pin::Pin, sync::Arc};
use tokio::sync::broadcast;

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct EventQuery {
    after: Option<u64>,
    event_epoch: Option<String>,
}

pub(super) async fn events(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: axum::http::HeaderMap,
    Query(query): Query<EventQuery>,
) -> axum::response::Response {
    let after = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .or(query.after);
    let expected_epoch = match query
        .event_epoch
        .as_deref()
        .map(uuid::Uuid::parse_str)
        .transpose()
    {
        Ok(epoch) => epoch,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":"invalid event epoch","code":"invalid_event_epoch"})),
            )
                .into_response();
        }
    };
    let Some(subscription) = state
        .backend
        .subscribe_events_with_epoch(&id, after, expected_epoch)
        .await
    else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error":"session not found"})),
        )
            .into_response();
    };
    if subscription.terminal && subscription.replay.is_empty() && !subscription.gap {
        return StatusCode::NO_CONTENT.into_response();
    }
    let mut shutdown = state.shutdown;
    Sse::new(
        authorized_events(
            event_stream(
                subscription.ready,
                subscription.replay,
                subscription.receiver,
                subscription.gap,
                subscription.after,
                subscription.terminal,
            ),
            state.security,
            headers,
        )
        .take_until(async move {
            if !*shutdown.borrow_and_update() {
                let _ = shutdown.changed().await;
            }
        }),
    )
    .keep_alive(axum::response::sse::KeepAlive::default())
    .into_response()
}

pub(super) fn event_stream(
    ready: Value,
    replay: Vec<BufferedEvent>,
    receiver: broadcast::Receiver<BufferedEvent>,
    gap: bool,
    after: Option<u64>,
    terminal: bool,
) -> impl Stream<Item = Result<Event, Infallible>> {
    let head: Vec<Result<Event, Infallible>> =
        std::iter::once(Ok(Event::default().event("ready").data(ready.to_string())))
            .chain(gap.then(|| {
                Ok(Event::default()
                    .event("resync_required")
                    .data("{\"type\":\"resync_required\"}"))
            }))
            .collect();
    let events = if terminal {
        Either::Left(stream::iter(replay.into_iter().map(StreamItem::Event)))
    } else {
        Either::Right(rpi_extcore::events::replay_stream(replay, receiver, after))
    };
    let tail = stream::unfold(Some(Box::pin(events)), |events| async move {
        let mut events = events?;
        let (output, closed) = match events.next().await? {
            StreamItem::Event(event) => {
                let closed = event.value["type"] == "host_closed";
                (to_sse(event), closed)
            }
            StreamItem::ResyncRequired { dropped } => (
                Event::default()
                    .event("resync_required")
                    .data(json!({"type":"resync_required","code":"event_stream_lagged","dropped":dropped}).to_string()),
                false,
            ),
        };
        Some((Ok(output), (!closed).then_some(events)))
    });
    stream::iter(head).chain(tail)
}

// The middleware checks only the initial HTTP request. A long-lived stream must
// also stop after another tab logs out, sharing is revoked or the lease expires.
pub(super) fn authorized_events(
    events: impl Stream<Item = Result<Event, Infallible>> + Send + 'static,
    security: Arc<Security>,
    headers: axum::http::HeaderMap,
) -> impl Stream<Item = Result<Event, Infallible>> {
    let security_for_wait = security.clone();
    let headers_for_wait = headers.clone();
    let invalidation: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(async move {
        if !security_for_wait.enabled() {
            std::future::pending::<()>().await;
        }
        if let Some(lease) = security_for_wait.lease_for(&headers_for_wait).await {
            security_for_wait
                .access_state()
                .wait_invalidated(&lease)
                .await;
        }
    });
    stream::unfold(
        (Box::pin(events), invalidation),
        move |(mut events, mut invalidation)| {
            let security = security.clone();
            let headers = headers.clone();
            async move {
                tokio::select! {
                    biased;
                    _ = &mut invalidation => None,
                    event = events.next() => {
                        let event = event?;
                        if !security.authorized(&headers).await {
                            return None;
                        }
                        Some((event, (events, invalidation)))
                    }
                }
            }
        },
    )
}

pub(super) fn to_sse(mut event: BufferedEvent) -> Event {
    rpi_extcore::timing::refresh_event(&mut event.value);
    let event_type = event
        .value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("message");
    Event::default()
        .event(event_type)
        .id(event.seq.to_string())
        .data(event.value.to_string())
}

pub(super) fn routes() -> axum::Router<AppState> {
    axum::Router::new().route("/api/v1/sessions/{id}/events", axum::routing::get(events))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn terminal_event_ends_the_stream_even_if_the_host_is_still_owned() {
        let (sender, receiver) = broadcast::channel(4);
        let stream = event_stream(
            json!({"type":"ready"}),
            Vec::new(),
            receiver,
            false,
            None,
            false,
        );
        futures_util::pin_mut!(stream);
        assert!(stream.next().await.is_some());
        sender
            .send(BufferedEvent {
                seq: 1,
                value: json!({"type":"host_closed"}),
            })
            .unwrap();
        let terminal = stream.next().await.expect("terminal SSE frame").unwrap();
        assert!(format!("{terminal:?}").contains("host_closed"));
        let end = tokio::time::timeout(Duration::from_millis(100), stream.next())
            .await
            .expect("the terminal SSE stream is still waiting on the host");
        assert!(end.is_none());
    }

    #[tokio::test]
    async fn resume_at_a_terminal_boundary_does_not_wait_for_an_event() {
        let (_sender, receiver) = broadcast::channel(4);
        let stream = event_stream(
            json!({"type":"ready"}),
            Vec::new(),
            receiver,
            false,
            Some(1),
            true,
        );
        futures_util::pin_mut!(stream);
        assert!(stream.next().await.is_some());
        let end = tokio::time::timeout(Duration::from_millis(100), stream.next())
            .await
            .expect("the completed SSE cursor is still waiting on the host");
        assert!(end.is_none());
    }
}
