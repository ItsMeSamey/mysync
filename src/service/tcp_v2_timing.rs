//! Test-only, explicitly enabled aggregate timings for owned TCP fixtures.
//! Durations overlap: do not add round-trip, encoding and network durations.

use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Default, Serialize)]
pub(super) struct DurationTotals {
    count: u64,
    total_ns: u128,
    max_ns: u128,
}

impl DurationTotals {
    fn add(&mut self, duration: Duration) {
        self.count = self.count.saturating_add(1);
        self.total_ns = self.total_ns.saturating_add(duration.as_nanos());
        self.max_ns = self.max_ns.max(duration.as_nanos());
    }
}

#[derive(Clone, Default, Serialize)]
pub(super) struct Snapshot {
    payload_chunks: u64,
    payload_bytes: u64,
    encoded_frame_bytes: u64,
    serialization: DurationTotals,
    network_admission_and_encrypted_write: DurationTotals,
    payload_to_remote_consumed: DurationTotals,
    consumed_after_network_send: DurationTotals,
    consumed_before_network_send_finished: u64,
    network_send_failures: u64,
    rejected_consumed_delivery: u64,
    unmatched_consumed: u64,
    replaced_pending: u64,
    pending_payloads: u64,
}

struct Pending {
    started: Instant,
    network_finished: Option<Instant>,
    consumed: Option<Instant>,
}

#[derive(Default)]
struct State {
    snapshot: Snapshot,
    pending: BTreeMap<u64, Pending>,
}

#[derive(Default)]
pub(super) struct Observer {
    state: Mutex<State>,
}

impl Observer {
    pub(super) fn begin(&self, sequence: u64, payload_bytes: usize) -> Instant {
        let started = Instant::now();
        self.begin_at(sequence, payload_bytes, started);
        started
    }

    fn begin_at(&self, sequence: u64, payload_bytes: usize, started: Instant) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.pending.contains_key(&sequence)
            || state.pending.len() >= super::controlled_io::MAX_TCP_WINDOW
        {
            state.snapshot.replaced_pending = state.snapshot.replaced_pending.saturating_add(1);
            return;
        }
        state.snapshot.payload_chunks = state.snapshot.payload_chunks.saturating_add(1);
        state.snapshot.payload_bytes = state
            .snapshot
            .payload_bytes
            .saturating_add(payload_bytes as u64);
        state.pending.insert(
            sequence,
            Pending {
                started,
                network_finished: None,
                consumed: None,
            },
        );
    }

    pub(super) fn encoded(&self, started: Instant, frame_bytes: usize) {
        let elapsed = started.elapsed();
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.snapshot.serialization.add(elapsed);
        state.snapshot.encoded_frame_bytes = state
            .snapshot
            .encoded_frame_bytes
            .saturating_add(frame_bytes as u64);
    }

    pub(super) fn sent(&self, sequence: u64, network_started: Instant, successful: bool) {
        self.sent_at(sequence, network_started, Instant::now(), successful);
    }

    fn sent_at(
        &self,
        sequence: u64,
        network_started: Instant,
        finished: Instant,
        successful: bool,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state
            .snapshot
            .network_admission_and_encrypted_write
            .add(finished.duration_since(network_started));
        if !successful {
            state.snapshot.network_send_failures =
                state.snapshot.network_send_failures.saturating_add(1);
            // No remote consumption is inferred when the underlying send failed.
            return;
        }
        if let Some(pending) = state.pending.get_mut(&sequence) {
            pending.network_finished = Some(finished);
        }
        Self::settle(&mut state, sequence);
    }

    /// Keep observation and the actual synchronous queue handoff ordered. A
    /// newly awakened pump may advance immediately on another executor thread.
    pub(super) fn deliver_consumed<T, E>(
        &self,
        sequence: u64,
        deliver: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let arrived = Instant::now();
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let result = deliver();
        if result.is_ok() {
            Self::consumed_at(&mut state, sequence, arrived);
        } else {
            state.snapshot.rejected_consumed_delivery =
                state.snapshot.rejected_consumed_delivery.saturating_add(1);
        }
        result
    }

    fn consumed_at(state: &mut State, sequence: u64, arrived: Instant) {
        let started = match state.pending.get_mut(&sequence) {
            Some(pending) if pending.consumed.is_none() => {
                pending.consumed = Some(arrived);
                pending.started
            }
            _ => {
                state.snapshot.unmatched_consumed =
                    state.snapshot.unmatched_consumed.saturating_add(1);
                return;
            }
        };
        state
            .snapshot
            .payload_to_remote_consumed
            .add(arrived.duration_since(started));
        Self::settle(state, sequence);
    }

    fn settle(state: &mut State, sequence: u64) {
        let Some(pending) = state.pending.get(&sequence) else {
            return;
        };
        let (Some(sent), Some(consumed)) = (pending.network_finished, pending.consumed) else {
            return;
        };
        if consumed < sent {
            state.snapshot.consumed_before_network_send_finished = state
                .snapshot
                .consumed_before_network_send_finished
                .saturating_add(1);
            state
                .snapshot
                .consumed_after_network_send
                .add(Duration::ZERO);
        } else {
            state
                .snapshot
                .consumed_after_network_send
                .add(consumed.duration_since(sent));
        }
        state.pending.remove(&sequence);
    }

    pub(super) fn snapshot(&self) -> Snapshot {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        Snapshot {
            pending_payloads: state.pending.len() as u64,
            ..state.snapshot.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consumption_before_network_completion_is_overlap_not_negative_wait() {
        let observer = Observer::default();
        let start = Instant::now();
        observer.begin_at(1, 65_536, start);
        {
            let mut state = observer.state.lock().unwrap();
            Observer::consumed_at(&mut state, 1, start + Duration::from_millis(4));
        }
        assert_eq!(observer.snapshot().pending_payloads, 1);
        observer.sent_at(
            1,
            start + Duration::from_millis(1),
            start + Duration::from_millis(5),
            true,
        );
        let snapshot = observer.snapshot();
        assert_eq!(snapshot.payload_to_remote_consumed.total_ns, 4_000_000);
        assert_eq!(
            snapshot.network_admission_and_encrypted_write.total_ns,
            4_000_000
        );
        assert_eq!(snapshot.consumed_after_network_send.total_ns, 0);
        assert_eq!(snapshot.consumed_before_network_send_finished, 1);
        assert_eq!(snapshot.pending_payloads, 0);
    }

    #[test]
    fn send_completion_then_matching_consumption_records_only_remaining_wait() {
        let windowed = Observer::default();
        let epoch = Instant::now();
        for sequence in 1..=4 {
            windowed.begin_at(sequence, 65_536, epoch);
            windowed.sent_at(sequence, epoch, epoch + Duration::from_millis(1), true);
        }
        assert_eq!(windowed.snapshot().pending_payloads, 4);
        for sequence in 1..=4 {
            let mut state = windowed.state.lock().unwrap();
            Observer::consumed_at(&mut state, sequence, epoch + Duration::from_millis(2));
        }
        let complete = windowed.snapshot();
        assert_eq!(complete.payload_bytes, 4 * 65_536);
        assert_eq!(complete.payload_to_remote_consumed.count, 4);
        assert_eq!(complete.pending_payloads, 0);
        assert_eq!(complete.replaced_pending, 0);
        assert_eq!(complete.unmatched_consumed, 0);
        let observer = Observer::default();
        let start = Instant::now();
        observer.begin_at(7, 10, start);
        observer.sent_at(
            7,
            start + Duration::from_millis(1),
            start + Duration::from_millis(3),
            true,
        );
        {
            let mut state = observer.state.lock().unwrap();
            Observer::consumed_at(&mut state, 8, start + Duration::from_millis(4));
            Observer::consumed_at(&mut state, 7, start + Duration::from_millis(6));
        }
        let snapshot = observer.snapshot();
        assert_eq!(snapshot.unmatched_consumed, 1);
        assert_eq!(snapshot.payload_to_remote_consumed.count, 1);
        assert_eq!(snapshot.consumed_after_network_send.total_ns, 3_000_000);
        assert_eq!(snapshot.pending_payloads, 0);
    }

    #[test]
    fn rejected_delivery_and_failed_send_never_infer_remote_consumption() {
        let observer = Observer::default();
        let start = observer.begin(1, 20);
        assert_eq!(
            observer.deliver_consumed(1, || Err::<(), _>("closed")),
            Err("closed")
        );
        observer.sent(1, start, false);
        let snapshot = observer.snapshot();
        assert_eq!(snapshot.payload_to_remote_consumed.count, 0);
        assert_eq!(snapshot.pending_payloads, 1);
        assert_eq!(snapshot.rejected_consumed_delivery, 1);
        assert_eq!(snapshot.network_send_failures, 1);
    }
}
