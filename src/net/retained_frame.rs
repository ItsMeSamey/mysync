//! Additive local queue/write settlement. Existing PendingPeerFrame::wait is unchanged.
//! A timeout still stops its exact transport generation and remains a failure,
//! but does not discard the original queue/writer acknowledgement.
use super::{PEER_SEND_TIMEOUT, PendingPeerFrame, request_connection_stop};
use tokio::time::Instant;

type Result = std::result::Result<(), String>;
pub(crate) struct RetainedPeerFrame {
    pending: PendingPeerFrame,
    deadline: Instant,
    timed_out: bool,
    result: Option<Result>,
}
impl PendingPeerFrame {
    pub(crate) fn retain(self) -> RetainedPeerFrame {
        RetainedPeerFrame::new(self, PEER_SEND_TIMEOUT)
    }
}
impl RetainedPeerFrame {
    fn new(pending: PendingPeerFrame, timeout: std::time::Duration) -> Self {
        Self {
            pending,
            deadline: Instant::now() + timeout,
            timed_out: false,
            result: None,
        }
    }
    /// Caller retains this exact value across cancellation. Completion is local
    /// queue/writer settlement, never acknowledgement of remote mesh delivery.
    /// After a deadline, cleanup can remain pending until the original sender
    /// completes or is dropped; no replacement waiter or fabricated receipt.
    pub(crate) async fn settle(&mut self) -> Result {
        if let Some(result) = &self.result {
            return result.clone();
        }
        let outcome = if self.timed_out {
            (&mut self.pending.ack).await
        } else {
            match tokio::time::timeout_at(self.deadline, &mut self.pending.ack).await {
                Ok(outcome) => outcome,
                Err(_) => {
                    self.timed_out = true;
                    request_connection_stop(
                        &self.pending.connections,
                        self.pending.peer,
                        Some(self.pending.generation),
                    );
                    (&mut self.pending.ack).await
                }
            }
        };
        let settled = match outcome {
            Ok(result) => result.map(|_| ()),
            Err(_) => {
                Err("peer queue/writer ended without a successful write acknowledgement".into())
            }
        };
        let result = if self.timed_out {
            Err(match settled {
                Ok(()) => "peer stream write timed out; original local write later settled".into(),
                Err(error) => {
                    format!("peer stream write timed out; original local settlement: {error}")
                }
            })
        } else {
            settled
        };
        self.result = Some(result.clone());
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };
    use tokio::sync::oneshot;

    fn pending(
        timeout: Duration,
    ) -> (
        RetainedPeerFrame,
        oneshot::Sender<std::result::Result<Option<super::super::PeerCloseFuture>, String>>,
    ) {
        let (tx, ack) = oneshot::channel();
        let pending = PendingPeerFrame {
            connections: Arc::new(Mutex::new(super::super::ConnectionTable::default())),
            peer: [7; 32],
            generation: 9,
            ack,
        };
        (RetainedPeerFrame::new(pending, timeout), tx)
    }
    #[tokio::test]
    async fn timeout_retains_original_ack_until_delayed_local_settlement() {
        let (mut pending, tx) = pending(Duration::from_millis(1));
        assert!(
            tokio::time::timeout(Duration::from_millis(10), pending.settle())
                .await
                .is_err()
        );
        assert!(pending.timed_out);
        assert!(pending.result.is_none());
        assert!(!tx.is_closed());
        assert!(tx.send(Ok(None)).is_ok());
        let error = pending.settle().await.unwrap_err();
        assert!(error.contains("timed out"));
        assert_eq!(pending.settle().await.unwrap_err(), error);
    }
    #[tokio::test]
    async fn cancelled_wait_preserves_sender_and_original_deadline() {
        let (mut pending, tx) = pending(Duration::from_secs(30));
        let deadline = pending.deadline;
        assert!(
            tokio::time::timeout(Duration::from_millis(1), pending.settle())
                .await
                .is_err()
        );
        assert_eq!(pending.deadline, deadline);
        assert!(!pending.timed_out);
        assert!(!tx.is_closed());
        assert!(tx.send(Ok(None)).is_ok());
        assert_eq!(pending.settle().await, Ok(()));
        assert_eq!(pending.settle().await, Ok(()));
    }
    #[tokio::test]
    async fn lost_local_writer_receipt_is_failure_even_after_settlement() {
        let (mut pending, tx) = pending(Duration::from_secs(30));
        drop(tx);
        assert!(
            pending
                .settle()
                .await
                .unwrap_err()
                .contains("without a successful")
        );
    }
}
