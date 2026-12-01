use crate::access::{AccessState, AuthLease};
use futures_util::{stream, Stream, StreamExt};
use std::{future::Future, pin::Pin};

/// Guard a protocol-owned event stream with a revocable authorization Lease.
///
/// The transport layer owns only lifecycle and authorization checks. Event
/// payloads, replay cursors and resync semantics remain owned by the caller.
pub fn authorized_stream<S, T, E>(
    events: S,
    access: AccessState,
    lease: AuthLease,
) -> impl Stream<Item = Result<T, E>> + Send
where
    S: Stream<Item = Result<T, E>> + Send + 'static,
    T: Send + 'static,
    E: Send + 'static,
{
    let invalidation_access = access.clone();
    let invalidation_lease = lease.clone();
    let invalidation: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(async move {
        invalidation_access
            .wait_invalidated(&invalidation_lease)
            .await;
    });
    stream::unfold(
        (Box::pin(events), invalidation, access, lease),
        |(mut events, mut invalidation, access, lease)| async move {
            tokio::select! {
                biased;
                _ = &mut invalidation => None,
                // Both checks use the same access state. Keep polling
                // invalidation while the per-event authorization can wait.
                item = async {
                    let item = events.next().await?;
                    access.while_authorized(&lease).await.then_some(item)
                } => {
                    Some((item?, (events, invalidation, access, lease)))
                }
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use std::time::Duration;
    use tokio::task::{consume_budget, coop::has_budget_remaining};

    #[tokio::test]
    async fn stream_delivers_an_event_when_invalidation_yields_with_a_lock() {
        let access = AccessState::new(true, 4);
        let lease = access
            .issue(
                crate::access::PrincipalId::new("stream").unwrap(),
                Duration::from_secs(60),
            )
            .await
            .unwrap();
        let poll_budget = tokio::spawn(async {
            let mut used = 0;
            while has_budget_remaining() {
                consume_budget().await;
                used += 1;
            }
            used
        })
        .await
        .unwrap();

        let mut reader = tokio::spawn(async move {
            let stream = authorized_stream(stream::iter([Ok::<u8, ()>(42)]), access, lease);
            futures_util::pin_mut!(stream);
            // Leave one budget unit so invalidation takes the first access
            // lock, then yields before it can take the second and release both.
            for _ in 1..poll_budget {
                consume_budget().await;
            }
            stream.next().await
        });
        let result = tokio::time::timeout(Duration::from_secs(1), &mut reader).await;
        reader.abort();
        assert_eq!(
            result
                .expect("authorization stalled the event stream")
                .unwrap(),
            Some(Ok(42))
        );
    }

    #[tokio::test]
    async fn revoked_lease_stops_a_protocol_owned_stream() {
        let access = AccessState::new(true, 4);
        let lease = access
            .issue(
                crate::access::PrincipalId::new("stream").unwrap(),
                Duration::from_secs(60),
            )
            .await
            .unwrap();
        let mut guarded = Box::pin(authorized_stream::<_, u8, ()>(
            futures_util::stream::pending(),
            access.clone(),
            lease.clone(),
        ));
        access.revoke(&lease).await;
        assert!(tokio::time::timeout(Duration::from_secs(1), guarded.next())
            .await
            .unwrap()
            .is_none());
    }
}
