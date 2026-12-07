//! Finite unit regressions for the actual private runner04 delivery protocol.
//!
//! This fixture only retains outgoing Wake operations so tests can control their
//! delivery. Sender, Receiver, acknowledgment, queue bounds, and budget are the
//! production implementation; no queue model or native adapter is substituted.
//! These definitions have not been compiled or executed.

use super::{BridgeEvent, OpaqueId, Receiver, Sender, Wake, channel};
use crate::core::widget::{Operation, operation};
use accesskit::{Action, ActionRequest, NodeId, TreeId};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};

#[derive(Clone, Default)]
struct DeferredWakes(Arc<Mutex<VecDeque<Wake>>>);

impl DeferredWakes {
    fn pending(&self) -> usize {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    fn take_next(&self) -> Wake {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
            .expect("the bridge must have emitted a wake")
    }

    fn acknowledge_next(&self) {
        // The canonical run_action calls this same finish method after its
        // widget traversal, including when the window collection is empty.
        // Calling it here does not qualify that runner or native delivery.
        assert!(matches!(
            self.take_next().finish(),
            operation::Outcome::None
        ));
    }
}

fn fixture() -> (Sender, Receiver, DeferredWakes) {
    let wakes = DeferredWakes::default();
    let emitted = wakes.clone();
    let (sender, receiver) = channel(move |wake| {
        emitted
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(wake);
    });
    (sender, receiver, wakes)
}

fn request(sequence: u64) -> BridgeEvent {
    BridgeEvent {
        window: OpaqueId::new(),
        node_lease: Weak::new(),
        epoch: 1,
        request: ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: NodeId(sequence + 1),
            data: None,
        },
    }
}

fn sequence(event: BridgeEvent) -> u64 {
    event.request.target_node.0 - 1
}

#[test]
fn matching_wake_is_required_before_last_request_can_be_popped() {
    let (sender, receiver, wakes) = fixture();
    sender.send(Some(request(0)));
    assert_eq!(wakes.pending(), 1);

    // In02, this pop consumed the last request before its raw wake arrived,
    // clearing wake_pending and allowing a second raw wake to accumulate.
    assert!(receiver.pop().is_none());
    sender.send(Some(request(1)));
    sender.send(None);
    assert_eq!(wakes.pending(), 1);

    wakes.acknowledge_next();
    assert_eq!(sequence(receiver.pop().expect("first request")), 0);
    assert_eq!(sequence(receiver.pop().expect("second request")), 1);
    assert!(receiver.pop().is_none());
    assert_eq!(wakes.pending(), 0);
}

#[test]
fn acknowledging_another_inbox_does_not_release_requests() {
    let (sender, receiver, wakes) = fixture();
    let (other_sender, other_receiver, other_wakes) = fixture();
    sender.send(Some(request(0)));
    other_sender.send(Some(request(10)));

    // This is a real tagged wake from another inbox, not a fabricated ack flag.
    other_wakes.acknowledge_next();
    assert!(receiver.pop().is_none());
    assert_eq!(wakes.pending(), 1);
    assert_eq!(sequence(other_receiver.pop().expect("other request")), 10);

    wakes.acknowledge_next();
    assert_eq!(sequence(receiver.pop().expect("own request")), 0);
    assert_eq!(wakes.pending(), 0);
}

#[test]
fn finite_callback_refill_stops_after_eight_until_next_tagged_wake() {
    let (sender, receiver, wakes) = fixture();
    for index in 0..13 {
        sender.send(Some(request(index)));
    }
    assert_eq!(wakes.pending(), 1);
    wakes.acknowledge_next();

    // A finite normal callback sequence refills the actual production queue.
    for index in 0..8 {
        assert_eq!(sequence(receiver.pop().expect("first batch")), index);
        if index < 5 {
            sender.send(Some(request(13 + index)));
        }
        if index < 7 {
            assert_eq!(wakes.pending(), 0);
        }
    }
    assert!(receiver.pop().is_none());
    assert_eq!(wakes.pending(), 1);

    // Refill while that fresh raw wake is delayed must remain coalesced.
    sender.send(Some(request(18)));
    sender.send(None);
    assert!(receiver.pop().is_none());
    assert_eq!(wakes.pending(), 1);

    wakes.acknowledge_next();
    for index in 8..16 {
        assert_eq!(sequence(receiver.pop().expect("second batch")), index);
    }
    assert!(receiver.pop().is_none());
    assert_eq!(wakes.pending(), 1);

    wakes.acknowledge_next();
    for index in 16..19 {
        assert_eq!(sequence(receiver.pop().expect("final batch")), index);
    }
    assert!(receiver.pop().is_none());
    assert_eq!(wakes.pending(), 0);
}

#[test]
fn capacity_rejects_overflow_without_later_replay() {
    let (sender, receiver, wakes) = fixture();
    for index in 0..33 {
        sender.send(Some(request(index)));
    }
    assert_eq!(wakes.pending(), 1);

    for batch in 0..4 {
        wakes.acknowledge_next();
        for offset in 0..8 {
            let expected = batch * 8 + offset;
            assert_eq!(
                sequence(receiver.pop().expect("accepted request")),
                expected
            );
        }
        assert!(receiver.pop().is_none());
        assert_eq!(wakes.pending(), usize::from(batch < 3));
    }

    // The rejected request32 must never be replayed when capacity returns.
    sender.send(Some(request(99)));
    wakes.acknowledge_next();
    assert_eq!(sequence(receiver.pop().expect("new admitted request")), 99);
    assert!(receiver.pop().is_none());
    assert_eq!(wakes.pending(), 0);
}

#[test]
fn activation_only_wake_rearms_without_creating_an_action() {
    let (sender, receiver, wakes) = fixture();
    sender.send(None);
    sender.send(None);
    assert_eq!(wakes.pending(), 1);
    assert!(receiver.pop().is_none());

    wakes.acknowledge_next();
    assert!(receiver.pop().is_none());
    assert_eq!(wakes.pending(), 0);

    sender.send(Some(request(0)));
    assert_eq!(wakes.pending(), 1);
    wakes.acknowledge_next();
    assert_eq!(sequence(receiver.pop().expect("later request")), 0);
    assert!(receiver.pop().is_none());
}

#[test]
fn receiver_drop_closes_queued_requests_and_delayed_wake() {
    let (sender, receiver, wakes) = fixture();
    sender.send(Some(request(0)));
    let delayed = wakes.take_next();
    let inbox_lifetime = sender.inbox.clone();

    drop(receiver);
    assert!(inbox_lifetime.upgrade().is_none());
    assert!(matches!(delayed.finish(), operation::Outcome::None));
    sender.send(Some(request(1)));
    sender.send(None);
    assert_eq!(wakes.pending(), 0);
}

#[test]
fn ordinary_buffers_preserve_queue_and_budget_until_both_are_consumed() {
    let (sender, receiver, wakes) = fixture();
    for index in 0..9 {
        sender.send(Some(request(index)));
    }
    wakes.acknowledge_next();
    let mut ordinary_events = vec!["earlier keyboard event"];
    let mut ordinary_messages: Vec<&str> = Vec::new();

    assert!(
        receiver
            .pop_when_idle(&ordinary_events, &ordinary_messages)
            .is_none()
    );
    assert!(
        receiver
            .pop_when_idle(&ordinary_events, &ordinary_messages)
            .is_none()
    );
    // This models only the caller's buffer boundary. It does not execute Iced
    // UI.update, reducer logic, AboutToWait, rendering, or native input.
    ordinary_events.clear();
    ordinary_messages.push("message produced by earlier input");
    assert!(
        receiver
            .pop_when_idle(&ordinary_events, &ordinary_messages)
            .is_none()
    );
    assert_eq!(wakes.pending(), 0);

    ordinary_messages.clear();
    for index in 0..8 {
        assert_eq!(
            sequence(
                receiver
                    .pop_when_idle(&ordinary_events, &ordinary_messages)
                    .expect("request after the ordinary buffers were consumed")
            ),
            index,
        );
    }
    // Blocked reads above must not have spent any of the eight-action budget.
    assert!(
        receiver
            .pop_when_idle(&ordinary_events, &ordinary_messages)
            .is_none()
    );
    assert_eq!(wakes.pending(), 1);
    wakes.acknowledge_next();
    assert_eq!(
        sequence(
            receiver
                .pop_when_idle(&ordinary_events, &ordinary_messages)
                .expect("remaining request after a new matching wake")
        ),
        8,
    );
    assert!(
        receiver
            .pop_when_idle(&ordinary_events, &ordinary_messages)
            .is_none()
    );
}
