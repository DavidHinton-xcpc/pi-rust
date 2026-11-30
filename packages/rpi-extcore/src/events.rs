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
    let live = stream::unfold((receiver, cursor), |(mut receiver, cursor)| async move {
        let mut lagged = false;
        loop {
            match receiver.recv().await {
                Ok(event) if event.seq <= cursor => continue,
                Ok(event) => {
                    // Replay may already cover the frames the receiver dropped.
                    // The next new event tells us which sequences are still missing.
                    let dropped = if lagged {
                        event.seq.saturating_sub(cursor).saturating_sub(1)
                    } else {
                        0
                    };
                    let gap = (dropped != 0).then_some(StreamItem::ResyncRequired { dropped });
                    let cursor = event.seq;
                    return Some(((gap, event), (receiver, cursor)));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => lagged = true,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    })
    .flat_map(|(gap, event)| {
        stream::iter(
            gap.into_iter()
                .chain(std::iter::once(StreamItem::Event(event))),
        )
    });
    stream::iter(replay.into_iter().map(StreamItem::Event)).chain(live)
}

/// A snapshot of the replay boundary, acquired after subscribing to live events.
pub struct Subscription {
    pub ready: serde_json::Value,
    pub replay: Vec<BufferedEvent>,
    pub receiver: broadcast::Receiver<BufferedEvent>,
    pub gap: bool,
    /// The replay boundary already includes the host's terminal event.
    pub terminal: bool,
    /// Set as soon as the native host starts closing.
    pub closing: tokio::sync::watch::Receiver<bool>,
    /// Effective cursor for live delivery after accounting for the host's boundary.
    pub after: Option<u64>,
}
impl Subscription {
    pub async fn new(session: &crate::host::HostSession, after: Option<u64>) -> Self {
        Self::new_with_epoch(session, after, None).await
    }

    pub async fn new_with_epoch(
        session: &crate::host::HostSession,
        after: Option<u64>,
        expected_epoch: Option<uuid::Uuid>,
    ) -> Self {
        let receiver = session.subscribe();
        let (after, gap, replay, terminal) =
            if expected_epoch.is_some_and(|expected| expected != session.event_epoch()) {
                let (latest, terminal) = session.replay_head().await;
                (Some(latest), true, Vec::new(), terminal)
            } else {
                let (latest, gap, replay, terminal) = session.buffered_subscription(after).await;
                // Legacy numeric cursors above the current head still receive
                // new events after this host's captured boundary.
                (
                    after.map(|cursor| cursor.min(latest)),
                    gap,
                    replay,
                    terminal,
                )
            };
        Self {
            ready: session.ready(),
            replay,
            receiver,
            gap,
            terminal,
            closing: session.closed_receiver(),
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
    async fn a_cursor_at_the_same_sequence_from_a_replaced_host_requires_resync() {
        let ready = json!({"type":"ready","protocol":"rpi","sessionId":"same-session"});
        let (writer, _peer) = tokio::io::duplex(1024);
        let (original, original_events) =
            crate::host::HostSession::test_connection_with_ready(writer, 8, ready.clone());
        original_events
            .send_projected(json!({"type":"message_start","text":"original"}))
            .await;
        let original_cursor = original.snapshot().await.last_seq;
        assert_eq!(original_cursor, 1);

        let (writer, _peer) = tokio::io::duplex(1024);
        let (replacement, replacement_events) =
            crate::host::HostSession::test_connection_with_ready(writer, 8, ready);
        replacement_events
            .send_projected(json!({"type":"message_start","text":"replacement"}))
            .await;
        assert_eq!(replacement.snapshot().await.last_seq, original_cursor);
        let legacy = Subscription::new(&replacement, Some(original_cursor)).await;
        assert!(!legacy.gap);
        let same_host =
            Subscription::new_with_epoch(&replacement, Some(0), Some(replacement.event_epoch()))
                .await;
        assert!(!same_host.gap);
        assert_eq!(same_host.replay.len(), 1);
        assert_eq!(same_host.replay[0].seq, 1);
        let subscription = Subscription::new_with_epoch(
            &replacement,
            Some(original_cursor),
            Some(original.event_epoch()),
        )
        .await;
        assert!(subscription.gap);
        assert!(subscription.replay.is_empty());
        assert_eq!(subscription.after, Some(1));
        replacement_events
            .send_projected(json!({"type":"message_update","text":"after capture"}))
            .await;
        let stream = replay_stream(
            subscription.replay,
            subscription.receiver,
            subscription.after,
        );
        futures_util::pin_mut!(stream);
        let event = tokio::time::timeout(Duration::from_millis(100), stream.next())
            .await
            .expect("the epoch mismatch hid a new live event");
        assert!(matches!(event, Some(StreamItem::Event(event)) if event.seq == 2));
    }

    #[tokio::test]
    async fn a_cursor_at_the_terminal_sequence_marks_the_replay_as_complete() {
        let (writer, _peer) = tokio::io::duplex(1024);
        let (session, events) = crate::host::HostSession::test_connection(writer, 8);
        let open = Subscription::new(&session, None).await;
        assert!(!open.terminal);
        events.send_projected(json!({"type":"host_closed"})).await;
        let closed = Subscription::new(&session, Some(1)).await;
        assert!(closed.terminal);
        assert!(closed.replay.is_empty());
    }

    #[tokio::test]
    async fn live_lag_only_counts_events_missing_after_replay() {
        let event = |seq| BufferedEvent {
            seq,
            value: json!({"type":"message_update"}),
        };
        for (replay_last, expected) in [
            (4, vec![Ok(1), Ok(2), Ok(3), Ok(4), Ok(5), Ok(6)]),
            (2, vec![Ok(1), Ok(2), Err(2), Ok(5), Ok(6)]),
        ] {
            let (sender, receiver) = broadcast::channel(2);
            for seq in 1..=6 {
                sender.send(event(seq)).unwrap();
            }
            drop(sender);
            let replay = (1..=replay_last).map(event).collect();
            let actual: Vec<_> = replay_stream(replay, receiver, Some(0))
                .map(|item| match item {
                    StreamItem::Event(event) => Ok(event.seq),
                    StreamItem::ResyncRequired { dropped } => Err(dropped),
                })
                .collect()
                .await;
            assert_eq!(actual, expected, "replay through sequence {replay_last}");
        }
    }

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
