use std::{future::Future, io, time::Duration};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;

#[derive(Clone, Copy)]
pub struct WriteTimeouts {
    /// Idle write budget while input is still open. None allows live backpressure.
    pub live: Option<Duration>,
    /// Idle write budget after input reports EOF.
    pub after_eof: Duration,
}

/// Write and flush caller-serialized bytes, resetting the idle budget after
/// each successful write. On error the caller owns closing the partial frame.
pub async fn write_frame(
    output: &mut (impl AsyncWrite + Unpin + ?Sized),
    mut frame: &[u8],
    input_eof: &mut watch::Receiver<bool>,
    timeouts: WriteTimeouts,
) -> io::Result<()> {
    while !frame.is_empty() {
        let written = with_timeout(output.write(frame), input_eof, timeouts).await?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        frame = &frame[written..];
    }
    with_timeout(output.flush(), input_eof, timeouts).await
}

async fn with_timeout<T>(
    operation: impl Future<Output = io::Result<T>>,
    input_eof: &mut watch::Receiver<bool>,
    timeouts: WriteTimeouts,
) -> io::Result<T> {
    let live = async {
        match timeouts.live {
            Some(duration) => tokio::time::sleep(duration).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(operation);
    tokio::select! {
        biased;
        result = &mut operation => result,
        true = async { input_eof.wait_for(|eof| *eof).await.is_ok() } => {
            tokio::time::timeout(timeouts.after_eof, operation)
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "stdout stalled after EOF"))?
        }
        () = live => Err(io::Error::new(io::ErrorKind::TimedOut, "stdout stalled")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    const TIMEOUTS: WriteTimeouts = WriteTimeouts {
        live: Some(Duration::from_secs(30)),
        after_eof: Duration::from_secs(2),
    };

    #[tokio::test(start_paused = true)]
    async fn live_and_eof_deadlines_bound_pending_writes() {
        for eof in [false, true] {
            let (mut out, mut peer) = tokio::io::duplex(1);
            let (input, mut eof_rx) = watch::channel(false);
            let start = tokio::time::Instant::now();
            let signal = async {
                assert_eq!(peer.read_u8().await.unwrap(), b'a');
                if eof {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    input.send_replace(true);
                }
            };
            let (result, ()) =
                tokio::join!(write_frame(&mut out, b"abc", &mut eof_rx, TIMEOUTS), signal);
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
            let expected = if eof {
                Duration::from_secs(3)
            } else {
                TIMEOUTS.live.unwrap()
            };
            assert_eq!(start.elapsed(), expected);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reading_in_chunks_keeps_a_half_closed_output_alive() {
        let (mut out, mut peer) = tokio::io::duplex(1);
        let (_input, mut eof_rx) = watch::channel(true);
        let client = async {
            for byte in b"abcd" {
                tokio::time::sleep(Duration::from_secs(1)).await;
                assert_eq!(peer.read_u8().await.unwrap(), *byte);
            }
        };
        let start = tokio::time::Instant::now();
        let write =
            tokio::spawn(
                async move { write_frame(&mut out, b"abcd", &mut eof_rx, TIMEOUTS).await },
            );
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(write, client)
        })
        .await
        .unwrap();
        result.unwrap().unwrap();
        assert!(start.elapsed() > TIMEOUTS.after_eof);
    }
}
