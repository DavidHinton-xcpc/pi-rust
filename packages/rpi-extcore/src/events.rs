//! Replay and live subscription ordering, independent of SSE or ACP.
use crate::host::BufferedEvent;
use futures_util::{
    stream::{self, Stream},
    StreamExt,
};
use tokio::sync::broadcast;

pub enum StreamItem {
    Event(BufferedEvent),
    ResyncRequired { dropped: u64 },
}

pub fn replay_stream(
    replay: Vec<BufferedEvent>,
    receiver: broadcast::Receiver<BufferedEvent>,
    after: Option<u64>,
) -> impl Stream<Item = StreamItem> {
    let cursor = replay
        .last()
        .map(|event| event.seq)
        .unwrap_or_default()
        .max(after.unwrap_or_default());
    stream::iter(replay.into_iter().map(StreamItem::Event)).chain(stream::unfold(
        (receiver, cursor),
        |(mut receiver, cursor)| async move {
            loop {
                match receiver.recv().await {
                    Ok(event) if event.seq <= cursor => continue,
                    Ok(event) => {
                        let cursor = event.seq;
                        return Some((StreamItem::Event(event), (receiver, cursor)));
                    }
                    Err(broadcast::error::RecvError::Lagged(dropped)) => {
                        return Some((StreamItem::ResyncRequired { dropped }, (receiver, cursor)))
                    }
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        },
    ))
}

/// A snapshot of the replay boundary, acquired after subscribing to live events.
pub struct Subscription {
    pub ready: serde_json::Value,
    pub replay: Vec<BufferedEvent>,
    pub receiver: broadcast::Receiver<BufferedEvent>,
    pub gap: bool,
    /// Effective cursor for live delivery after accounting for the host's boundary.
    pub after: Option<u64>,
}
impl Subscription {
    pub async fn new(session: &crate::host::HostSession, after: Option<u64>) -> Self {
        let receiver = session.subscribe();
        let (latest, gap, replay) = session.buffered_replay(after).await;
        // An older host instance may have issued a higher cursor. Report the
        // gap and accept events published after this host's captured boundary.
        let after = after.map(|cursor| cursor.min(latest));
        Self {
            ready: session.ready(),
            replay,
            receiver,
            gap,
            after,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    #[tokio::test]
    async fn a_cursor_from_an_older_host_does_not_hide_new_live_events() {
        let (writer, _peer) = tokio::io::duplex(1024);
        let (session, events) = crate::host::HostSession::test_connection(writer, 8);
        events.send_projected(json!({"type":"message_start"})).await;

        // A prior host instance could have published more events than this one.
        let subscription = Subscription::new(&session, Some(10)).await;
        assert!(subscription.gap);
        assert!(subscription.replay.is_empty());
        events.send_projected(json!({"type":"message_end"})).await;

        let stream = replay_stream(
            subscription.replay,
            subscription.receiver,
            subscription.after,
        );
        futures_util::pin_mut!(stream);
        let next = tokio::time::timeout(Duration::from_millis(100), stream.next())
            .await
            .expect("the stale cursor hid a new live event");
        assert!(matches!(next, Some(StreamItem::Event(event)) if event.seq == 2));
    }
}
