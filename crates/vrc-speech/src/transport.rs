//! Shared I/O mechanics. Each provider owns its handshake, error mapping and terminal events.

use std::time::Duration;

use futures_util::{Sink, SinkExt};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use crate::SpeechError;

/// Only an explicit `true` aborts a request. Dropping the sender during graceful
/// finish must leave the provider free to receive the final transcript and usage.
pub(crate) async fn wait_cancelled(cancel: &mut watch::Receiver<bool>) {
    if cancel.wait_for(|flag| *flag).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Prefer cancellation even when the sink is writable. A cancelled send may already
/// have queued its frame, so callers must retire the stream rather than retry it.
pub(crate) async fn send_ws_cancellable<S>(
    writer: &mut S,
    message: Message,
    cancel: &mut watch::Receiver<bool>,
) -> Result<(), SpeechError>
where
    S: Sink<Message, Error = WsError> + Unpin,
{
    tokio::select! {
        biased;
        _ = wait_cancelled(cancel) => Err(SpeechError::Cancelled),
        result = writer.send(message) => result.map_err(|e| SpeechError::Connection(e.to_string())),
    }
}

/// Give the close frame at most 100 ms to flush; teardown cannot change the session outcome.
pub(crate) async fn best_effort_close<S: Sink<Message> + Unpin>(writer: &mut S) {
    let _ = tokio::time::timeout(Duration::from_millis(100), writer.close()).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{FutureExt, sink};

    #[tokio::test]
    async fn dropped_sender_preserves_the_last_explicit_flag() {
        for flag in [false, true] {
            let (tx, mut rx) = watch::channel(false);
            tx.send(flag).unwrap();
            drop(tx);
            assert_eq!(wait_cancelled(&mut rx).now_or_never().is_some(), flag);
        }
    }

    #[tokio::test]
    async fn cancellation_interrupts_a_blocked_flush_and_wins_over_a_ready_sink() {
        let (tx, mut rx) = watch::channel(false);
        let mut blocked = Box::pin(sink::unfold((), |(), _: Message| {
            std::future::pending::<Result<(), WsError>>()
        }));
        {
            let send = send_ws_cancellable(&mut blocked, Message::Close(None), &mut rx);
            tokio::pin!(send);
            assert!(send.as_mut().now_or_never().is_none());
            tx.send(true).unwrap();
            assert!(matches!(send.await, Err(SpeechError::Cancelled)));
        }
        let mut ready = Box::pin(sink::unfold((), |(), _: Message| {
            std::future::ready(Ok::<_, WsError>(()))
        }));
        assert!(matches!(
            send_ws_cancellable(&mut ready, Message::Close(None), &mut rx).await,
            Err(SpeechError::Cancelled)
        ));
    }
}
