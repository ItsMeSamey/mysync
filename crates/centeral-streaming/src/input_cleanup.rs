#![forbid(unsafe_code)]

//! A backend-owned, one-entry release ledger. It never starts a task or admits
//! input. Provider retirement can complete while an explicit release retry
//! remains available through the same NativeBackend instance.

use crate::backend::{InputReleaseReport, ShutdownReport};
use crate::host_platform::BoxedInputSink;
use crate::input::{ControlStatus, InputHost, ReleaseReport};
use std::sync::Arc;
use tokio::sync::{Mutex, OwnedMutexGuard, watch};

type PendingHost = InputHost<BoxedInputSink>;

struct Pending {
    input: PendingHost,
    report: InputReleaseReport,
}

pub struct InputCleanupRegistry {
    slot: Arc<Mutex<Option<Pending>>>,
    status: watch::Sender<Option<InputReleaseReport>>,
}

impl Default for InputCleanupRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl InputCleanupRegistry {
    pub fn new() -> Self {
        let (status, _) = watch::channel(None);
        Self {
            slot: Arc::new(Mutex::new(None)),
            status,
        }
    }

    /// A snapshot contains only release counts and bounded diagnostics.
    pub fn status(&self) -> Option<InputReleaseReport> {
        self.status.borrow().clone()
    }

    /// The returned reservation holds the empty slot until hosting ends.
    /// A second host cannot consume resources before the first host's possible
    /// cleanup ledger has a guaranteed place to live.
    pub async fn reserve(self: &Arc<Self>) -> Result<HostReservation, String> {
        let slot = self.slot.clone().try_lock_owned().map_err(|_| {
            if self.status().is_some() {
                "Finish the pending input release before sharing again".to_string()
            } else {
                "Another desktop sharing operation is still active".to_string()
            }
        })?;
        if slot.is_some() {
            return Err("Finish the pending input release before sharing again".into());
        }
        Ok(HostReservation {
            registry: self.clone(),
            slot: Some(slot),
        })
    }

    /// Retry is release-only. The input owner remains inside the slot while its
    /// bounded OS calls await, so cancelling this future cannot lose the ledger.
    pub async fn retry(&self) -> ShutdownReport {
        let Some(snapshot) = self.status() else {
            return ShutdownReport {
                joined: true,
                ..ShutdownReport::default()
            };
        };
        let Ok(mut slot) = self.slot.try_lock() else {
            return ShutdownReport {
                joined: true,
                cleanup_pending: true,
                input_release: Some(snapshot),
                errors: vec!["Input cleanup is already being retried".into()],
            };
        };
        let Some(pending) = slot.as_mut() else {
            self.status.send_replace(None);
            return ShutdownReport {
                joined: true,
                ..ShutdownReport::default()
            };
        };
        // Use the last completed report, not the current held count: a cancelled
        // retry can have released some keys before its future was dropped.
        let before = (
            pending.report.unreleased_keys,
            pending.report.unreleased_buttons,
        );
        let release = pending.input.shutdown().await;
        merge_release(&mut pending.report, &release, before);
        let complete = release.is_complete();
        let report = pending.report.clone();
        if complete {
            // Clear only after actual releases completed. Previous errors stay
            // in the returned report; successful retry does not erase them.
            *slot = None;
            self.status.send_replace(None);
        } else {
            self.status.send_replace(Some(report.clone()));
        }
        ShutdownReport {
            joined: true,
            cleanup_pending: !complete,
            input_release: Some(report),
            errors: Vec::new(),
        }
    }
}

/// Holding the Tokio guard is the reservation; no separate worker or credential
/// file is needed. Dropping an unused reservation simply permits another host.
pub struct HostReservation {
    registry: Arc<InputCleanupRegistry>,
    slot: Option<OwnedMutexGuard<Option<Pending>>>,
}

impl HostReservation {
    pub fn status(&self) -> Option<InputReleaseReport> {
        self.registry.status()
    }

    /// Transfer is synchronous and leaves the caller's owner untouched on error.
    /// Only a closed host can enter the release ledger, and its platform hook
    /// removes capture/admission closures before the owner is published.
    pub fn retain(
        &mut self,
        input: &mut Option<PendingHost>,
        mut report: InputReleaseReport,
    ) -> Result<(), String> {
        let slot = self
            .slot
            .as_mut()
            .ok_or("The input cleanup reservation was already consumed")?;
        if slot.is_some() {
            return Err("The input cleanup reservation is occupied".into());
        }
        let host = input
            .as_mut()
            .ok_or("There is no input cleanup owner to retain")?;
        if host.status() != ControlStatus::Closed {
            return Err("Remote input must be closed before retaining its release ledger".into());
        }
        host.retire_for_cleanup()
            .map_err(|error| error.to_string())?;
        if let Some(latest) = host.cleanup_report() {
            report.unreleased_keys = latest.unreleased_keys;
            report.unreleased_buttons = latest.unreleased_buttons;
            report.unreleased_transient = latest.unreleased_transient;
            for error in &latest.errors {
                add_error(&mut report.errors, error);
            }
        }
        report.errors = bounded_errors(&report.errors);
        // No await or fallible operation occurs after removing the input owner.
        let host = input.take().expect("checked retained input owner");
        **slot = Some(Pending {
            input: host,
            report: report.clone(),
        });
        self.registry.status.send_replace(Some(report));
        self.slot.take();
        Ok(())
    }
}

fn merge_release(report: &mut InputReleaseReport, latest: &ReleaseReport, before: (usize, usize)) {
    report.released_keys = report
        .released_keys
        .saturating_add(before.0.saturating_sub(latest.unreleased_keys));
    report.released_buttons = report
        .released_buttons
        .saturating_add(before.1.saturating_sub(latest.unreleased_buttons));
    report.unreleased_keys = latest.unreleased_keys;
    report.unreleased_buttons = latest.unreleased_buttons;
    report.unreleased_transient = latest.unreleased_transient;
    for error in &latest.errors {
        add_error(&mut report.errors, error);
    }
}

fn bounded_errors(errors: &[String]) -> Vec<String> {
    let mut bounded = Vec::new();
    for error in errors {
        add_error(&mut bounded, error);
    }
    bounded
}

fn add_error(errors: &mut Vec<String>, error: &str) {
    let mut bounded = String::new();
    for character in error.chars() {
        let character = if character.is_control() {
            ' '
        } else {
            character
        };
        if bounded.len() + character.len_utf8() > 512 {
            break;
        }
        bounded.push(character);
    }
    if !errors.contains(&bounded) && errors.len() < 16 {
        errors.push(bounded);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{
        BackendInput, ControlBinding, InputEvent, InputGrants, InputPacket, InputSink, KeyState,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::Notify;

    #[derive(Default)]
    struct Calls {
        fail_release: AtomicBool,
        block_release: AtomicBool,
        block_key: AtomicUsize,
        release_entered: Notify,
        release_gate: Notify,
        releases: AtomicUsize,
        retired: AtomicBool,
    }

    struct FakeInput {
        calls: Arc<Calls>,
        admission_owner: Option<Arc<()>>,
    }

    impl InputSink for FakeInput {
        fn retire_for_cleanup(&mut self) -> Result<(), String> {
            self.calls.retired.store(true, Ordering::Release);
            self.admission_owner.take();
            Ok(())
        }

        async fn send(&mut self, event: BackendInput) -> Result<(), String> {
            match event {
                BackendInput::Key {
                    state: KeyState::Released,
                    code,
                } => {
                    self.calls.releases.fetch_add(1, Ordering::Relaxed);
                    let blocked = self.calls.block_key.load(Ordering::Acquire);
                    if self.calls.block_release.load(Ordering::Acquire)
                        && (blocked == 0 || blocked == usize::from(code))
                    {
                        self.calls.release_entered.notify_one();
                        self.calls.release_gate.notified().await;
                    }
                    if self.calls.fail_release.load(Ordering::Acquire) {
                        return Err("native key release unavailable".into());
                    }
                    Ok(())
                }
                BackendInput::Key {
                    state: KeyState::Pressed,
                    ..
                } => {
                    assert!(!self.calls.retired.load(Ordering::Acquire));
                    Ok(())
                }
                _ => Err("Unexpected fake input operation".into()),
            }
        }
    }

    async fn pending_host(calls: Arc<Calls>) -> (Option<PendingHost>, InputReleaseReport) {
        pending_host_with(calls, None, &[30]).await
    }

    async fn pending_host_with(
        calls: Arc<Calls>,
        admission_owner: Option<Arc<()>>,
        keys: &[u16],
    ) -> (Option<PendingHost>, InputReleaseReport) {
        let binding = ControlBinding {
            local_account: "owned-host".into(),
            remote_account: "owned-viewer".into(),
            session_id: "release-test".into(),
            generation: 1,
        };
        let mut host = InputHost::new(
            binding.clone(),
            BoxedInputSink::new(FakeInput {
                calls: calls.clone(),
                admission_owner,
            }),
            InputGrants {
                keyboard: true,
                pointer: false,
            },
        );
        host.apply(
            &binding,
            InputPacket {
                sequence: 1,
                input: InputEvent::Resume,
            },
        )
        .await
        .unwrap();
        for (index, code) in keys.iter().copied().enumerate() {
            host.apply(
                &binding,
                InputPacket {
                    sequence: index as u64 + 2,
                    input: InputEvent::Key {
                        code,
                        state: KeyState::Pressed,
                    },
                },
            )
            .await
            .unwrap();
        }
        calls.fail_release.store(true, Ordering::Release);
        let release = host.shutdown().await;
        assert_eq!(release.unreleased_keys, keys.len());
        assert_eq!(host.status(), ControlStatus::Closed);
        let report = InputReleaseReport {
            unreleased_keys: release.unreleased_keys,
            unreleased_buttons: release.unreleased_buttons,
            unreleased_transient: release.unreleased_transient,
            errors: release.errors,
            ..InputReleaseReport::default()
        };
        (Some(host), report)
    }

    #[tokio::test]
    async fn exclusive_reservation_and_pending_slot_do_not_overwrite_an_owner() {
        let registry = Arc::new(InputCleanupRegistry::new());
        let first = registry.reserve().await.unwrap();
        assert!(registry.reserve().await.is_err());
        drop(first);
        let mut reservation = registry.reserve().await.unwrap();
        let calls = Arc::new(Calls::default());
        let (mut host, report) = pending_host(calls.clone()).await;
        reservation.retain(&mut host, report).unwrap();
        assert!(host.is_none());
        assert!(calls.retired.load(Ordering::Acquire));
        assert_eq!(registry.status().unwrap().unreleased_keys, 1);
        assert!(registry.reserve().await.is_err());
        let second_calls = Arc::new(Calls::default());
        let (mut second, report) = pending_host(second_calls.clone()).await;
        assert!(reservation.retain(&mut second, report).is_err());
        assert!(second.is_some());
        assert_eq!(registry.status().unwrap().unreleased_keys, 1);
        calls.fail_release.store(false, Ordering::Release);
        assert!(!registry.retry().await.cleanup_pending);
        assert!(registry.reserve().await.is_ok());
        // The rejected owner remains in its caller and is explicitly released.
        let mut second = second.unwrap();
        second_calls.fail_release.store(false, Ordering::Release);
        let report = second.shutdown().await;
        assert!(report.is_complete());
    }

    #[tokio::test]
    async fn cancelled_partial_retry_keeps_ledger_and_counts_actual_release() {
        let registry = Arc::new(InputCleanupRegistry::new());
        let mut reservation = registry.reserve().await.unwrap();
        let calls = Arc::new(Calls::default());
        let (mut host, report) = pending_host_with(calls.clone(), None, &[30, 31]).await;
        reservation.retain(&mut host, report).unwrap();
        calls.fail_release.store(false, Ordering::Release);
        calls.block_key.store(31, Ordering::Release);
        calls.block_release.store(true, Ordering::Release);
        let mut retry = Box::pin(registry.retry());
        tokio::select! {
            _ = calls.release_entered.notified() => {}
            _ = &mut retry => panic!("The fake native release did not block"),
        }
        drop(retry);
        // The public snapshot is the previous completed attempt. The first key
        // has actually released, but cancellation must not fabricate a report.
        assert_eq!(registry.status().unwrap().unreleased_keys, 2);
        assert!(registry.reserve().await.is_err());
        calls.block_release.store(false, Ordering::Release);
        calls.fail_release.store(false, Ordering::Release);
        let report = registry.retry().await;
        assert!(report.joined);
        assert!(!report.cleanup_pending);
        assert_eq!(report.input_release.as_ref().unwrap().released_keys, 2);
        assert_eq!(report.input_release.as_ref().unwrap().unreleased_keys, 0);
        assert!(registry.status().is_none());
        // Two failed initial releases, two calls in the cancelled retry, and
        // only the still-held key in the final retry: no duplicate key-up.
        assert_eq!(calls.releases.load(Ordering::Relaxed), 5);
    }

    #[tokio::test]
    async fn successful_retry_preserves_prior_failure_and_counts_actual_release() {
        let registry = Arc::new(InputCleanupRegistry::new());
        let mut reservation = registry.reserve().await.unwrap();
        let calls = Arc::new(Calls::default());
        let (mut host, report) = pending_host(calls.clone()).await;
        reservation.retain(&mut host, report).unwrap();
        let failed = registry.retry().await;
        assert!(failed.joined && failed.cleanup_pending);
        assert_eq!(failed.input_release.as_ref().unwrap().unreleased_keys, 1);
        calls.fail_release.store(false, Ordering::Release);
        let completed = registry.retry().await;
        assert!(completed.joined && !completed.cleanup_pending);
        let release = completed.input_release.unwrap();
        assert_eq!(release.released_keys, 1);
        assert_eq!(release.unreleased_keys, 0);
        assert!(
            release
                .errors
                .iter()
                .any(|error| error == "native key release unavailable")
        );
        assert!(registry.status().is_none());
    }

    #[tokio::test]
    async fn retired_ledger_outlives_admission_owner_without_retaining_it() {
        let registry = Arc::new(InputCleanupRegistry::new());
        let mut reservation = registry.reserve().await.unwrap();
        let calls = Arc::new(Calls::default());
        let admission_owner = Arc::new(());
        let weak_owner = Arc::downgrade(&admission_owner);
        let (mut host, report) =
            pending_host_with(calls.clone(), Some(admission_owner.clone()), &[30]).await;
        drop(admission_owner);
        assert!(weak_owner.upgrade().is_some());
        reservation.retain(&mut host, report).unwrap();
        drop(reservation);
        assert!(weak_owner.upgrade().is_none());
        assert!(host.is_none());
        assert!(registry.status().is_some());
        calls.fail_release.store(false, Ordering::Release);
        let report = registry.retry().await;
        assert!(report.joined && !report.cleanup_pending);
        assert_eq!(report.input_release.unwrap().released_keys, 1);
    }

    #[tokio::test]
    async fn retry_does_not_wait_for_an_active_host_reservation() {
        let registry = Arc::new(InputCleanupRegistry::new());
        let _reservation = registry.reserve().await.unwrap();
        let report = tokio::time::timeout(std::time::Duration::from_millis(50), registry.retry())
            .await
            .expect("cleanup waited for a live host");
        assert!(report.joined);
        assert!(!report.cleanup_pending);
        assert!(report.input_release.is_none());
    }
}
