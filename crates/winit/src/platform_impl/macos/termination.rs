//! Platform-independent policy for one outstanding native termination request.
//! Kept separate so startup, duplicates, veto and completion can be tested
//! without treating a source test as a Cocoa runtime test.

use std::cell::RefCell;
use std::rc::Rc;

/// A native observer can adopt an already-scheduled default-mode event. Both
/// callbacks hold this slot, but exactly one can take its payload.
#[derive(Debug)]
pub(super) struct Deferred<T>(Rc<RefCell<Option<T>>>);

impl<T> Clone for Deferred<T> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<T> Deferred<T> {
    pub(super) fn new(event: T) -> Self {
        Self(Rc::new(RefCell::new(Some(event))))
    }

    pub(super) fn take(&self) -> Option<T> {
        self.0.borrow_mut().take()
    }

    pub(super) fn has_value(&self) -> bool {
        self.0.borrow().is_some()
    }
}

#[derive(Debug, Default)]
pub(super) struct Termination {
    next_id: u64,
    pending: Option<Pending>,
}

#[derive(Debug)]
struct Pending {
    id: u64,
    requested_windows: Vec<usize>,
    completing: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Request {
    Later,
    Reentrant,
    NoEventLoop,
}

impl Termination {
    pub(super) fn request(&mut self, in_use: bool, loop_available: bool) -> Request {
        if self.pending.is_some() {
            return Request::Later;
        }
        if in_use {
            return Request::Reentrant;
        }
        if !loop_available {
            return Request::NoEventLoop;
        }
        self.next_id = self
            .next_id
            .checked_add(1)
            .expect("termination request IDs exhausted");
        self.pending = Some(Pending {
            id: self.next_id,
            requested_windows: Vec::new(),
            completing: false,
        });
        Request::Later
    }

    pub(super) fn pending_id(&self) -> Option<u64> {
        self.pending
            .as_ref()
            .filter(|pending| !pending.completing)
            .map(|pending| pending.id)
    }

    pub(super) fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn begin_completion(&mut self) -> bool {
        let Some(pending) = self.pending.as_mut() else {
            return false;
        };
        if pending.completing {
            return false;
        }
        pending.completing = true;
        true
    }

    pub(super) fn close_requests(
        &mut self,
        windows: impl IntoIterator<Item = usize>,
    ) -> Vec<usize> {
        let Some(pending) = self.pending.as_mut() else {
            return Vec::new();
        };
        if pending.completing {
            return Vec::new();
        }
        let mut requests = Vec::new();
        for window in windows {
            if !pending.requested_windows.contains(&window) {
                pending.requested_windows.push(window);
                requests.push(window);
            }
        }
        requests
    }

    pub(super) fn finish(&mut self) -> bool {
        self.pending.take().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::{Deferred, Request, Termination};

    #[test]
    fn quit_waits_for_startup_windows_and_deduplicates_all_owned_windows() {
        let mut state = Termination::default();
        assert_eq!(state.request(false, true), Request::Later);
        let first = state.pending_id().unwrap();
        assert!(state.close_requests([]).is_empty());
        assert_eq!(state.pending_id(), Some(first));
        assert_eq!(state.request(false, true), Request::Later);
        assert_eq!(state.close_requests([7, 9, 7]), vec![7, 9]);
        assert_eq!(state.close_requests([9, 11]), vec![11]);
        assert!(state.begin_completion());
        assert!(!state.begin_completion());
        assert_eq!(state.pending_id(), None);
        assert_eq!(state.request(false, true), Request::Later);
        assert!(state.close_requests([12]).is_empty());
        assert!(state.has_pending());
        assert!(state.finish());
        assert!(!state.finish());
        assert!(state.close_requests([7]).is_empty());
    }

    #[test]
    fn veto_allows_a_new_request_and_reentrant_or_inactive_quit_does_not_strand_one() {
        let mut state = Termination::default();
        assert_eq!(state.request(true, true), Request::Reentrant);
        assert_eq!(state.pending_id(), None);
        assert_eq!(state.request(false, false), Request::NoEventLoop);
        assert_eq!(state.pending_id(), None);
        assert_eq!(state.request(false, true), Request::Later);
        let rejected = state.pending_id().unwrap();
        assert_eq!(state.close_requests([7]), vec![7]);
        assert!(state.finish()); // Explicit app veto has replied NO.
        assert_eq!(state.request(false, true), Request::Later);
        assert_ne!(state.pending_id(), Some(rejected));
        assert_eq!(state.close_requests([7]), vec![7]);
        assert_eq!(state.request(true, true), Request::Later);
        assert!(state.close_requests([7]).is_empty());
        assert!(state.begin_completion());
        assert_eq!(state.pending_id(), None);
        assert!(state.finish()); // Cleanup panic can still refuse the native reply.
        assert!(!state.has_pending());
        assert_eq!(state.request(false, true), Request::Later);
        assert_eq!(state.close_requests([7]), vec![7]);
        assert!(state.begin_completion());
        assert!(state.finish()); // A later accepted close can reply YES.
    }

    #[test]
    fn native_adoption_and_veto_preserve_deferred_events_exactly_once_in_order() {
        let first = Deferred::new("first");
        let ordinary_callback = first.clone();
        assert_eq!(ordinary_callback.take(), Some("first"));
        assert_eq!(first.take(), None); // Ordinary delivery may win the race.

        let mut state = Termination::default();
        assert_eq!(state.request(false, true), Request::Later);
        let old_request = state.pending_id().unwrap();
        let mut tracked = vec![Deferred::new("resize"), Deferred::new("destroyed")];
        let ordinary_callbacks = tracked.clone();
        let modal_batch = tracked.clone();
        let mut delivered = vec![modal_batch[0].take().unwrap()];
        assert!(state.finish()); // Callback refuses the close after the first event.
        let after_veto = tracked.clone(); // Unread slots remain discoverable.
        assert_ne!(state.pending_id(), Some(old_request));
        assert_eq!(state.request(false, true), Request::Later);
        assert_ne!(state.pending_id(), Some(old_request));
        for slot in &tracked {
            // A fresh native request can adopt the remainder.
            if let Some(event) = slot.take() {
                delivered.push(event);
            }
        }
        for slot in ordinary_callbacks.into_iter().chain(after_veto) {
            assert_eq!(slot.take(), None); // Stale scheduled callbacks are no-ops.
        }
        assert_eq!(delivered, vec!["resize", "destroyed"]);
        tracked.retain(Deferred::has_value);
        assert!(tracked.is_empty()); // Normal pruning does not retain consumed slots.
    }
}
