//! Retained terminal cleanup coordination. A retry request never drops an owner.
#[cfg(all(
    feature = "terminal",
    any(windows, all(unix, not(target_os = "android")))
))]
use std::io;
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupPhase {
    WaitingRetry,
    Retrying,
    Resolved,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanupFailure {
    pub session_id: String,
    pub attempt: String,
    pub first_error: String,
    pub latest_error: String,
    pub retry_epoch: u64,
    pub phase: CleanupPhase,
}

impl CleanupFailure {
    pub fn pending(&self) -> bool {
        self.phase != CleanupPhase::Resolved
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CleanupStatus {
    pub first_error: Option<String>,
    pub unresolved_error: Option<String>,
    pub failures: Vec<CleanupFailure>,
}

impl CleanupStatus {
    pub fn pending(&self) -> bool {
        self.unresolved_error.is_some() || self.failures.iter().any(CleanupFailure::pending)
    }

    pub(super) fn parked_error(&self, epoch: u64) -> Option<String> {
        self.unresolved_error.clone().or_else(|| {
            self.failures
                .iter()
                .find(|failure| {
                    failure.phase == CleanupPhase::WaitingRetry && failure.retry_epoch >= epoch
                })
                .map(|failure| failure.latest_error.clone())
        })
    }
}

#[derive(Clone)]
#[cfg_attr(
    not(all(
        feature = "terminal",
        any(windows, all(unix, not(target_os = "android")))
    )),
    allow(dead_code)
)]
pub(super) struct CleanupCoordinator {
    stop: watch::Sender<bool>,
    requests: watch::Receiver<u64>,
    status: watch::Sender<CleanupStatus>,
}

impl CleanupCoordinator {
    pub(super) fn settled(&self, error: &str) {
        self.status.send_modify(|status| {
            status.first_error.get_or_insert_with(|| error.to_owned());
        });
    }

    pub(super) fn unresolved(&self, error: &str) {
        self.status.send_modify(|status| {
            status.first_error.get_or_insert_with(|| error.to_owned());
            status
                .unresolved_error
                .get_or_insert_with(|| error.to_owned());
        });
        let _ = self.stop.send(true);
    }
}

pub(super) fn channel(
    stop: watch::Sender<bool>,
) -> (
    CleanupCoordinator,
    watch::Sender<u64>,
    watch::Receiver<CleanupStatus>,
) {
    let (requests, received) = watch::channel(0);
    let (status, observed) = watch::channel(CleanupStatus::default());
    (
        CleanupCoordinator {
            stop,
            requests: received,
            status,
        },
        requests,
        observed,
    )
}

#[cfg(all(
    feature = "terminal",
    any(windows, all(unix, not(target_os = "android")))
))]
impl CleanupCoordinator {
    pub(super) fn session(&self, key: &(String, String)) -> CleanupRetry {
        CleanupRetry {
            coordinator: self.clone(),
            key: key.clone(),
            attempted_epoch: *self.requests.borrow(),
        }
    }
}

#[cfg(all(
    feature = "terminal",
    any(windows, all(unix, not(target_os = "android")))
))]
pub(super) struct CleanupRetry {
    coordinator: CleanupCoordinator,
    key: (String, String),
    attempted_epoch: u64,
}

#[cfg(all(
    feature = "terminal",
    any(windows, all(unix, not(target_os = "android")))
))]
impl CleanupRetry {
    /// Keep the caller's process owner alive while waiting for an explicit retry.
    /// Shutdown/channel closure is never permission to forget unresolved handles.
    pub(super) async fn park(&mut self, error: &io::Error) {
        let message = super::bounded_error(error);
        self.coordinator.status.send_modify(|status| {
            status.first_error.get_or_insert_with(|| message.clone());
            if let Some(failure) = status
                .failures
                .iter_mut()
                .find(|failure| failure.session_id == self.key.0 && failure.attempt == self.key.1)
            {
                failure.latest_error = message.clone();
                failure.retry_epoch = self.attempted_epoch;
                failure.phase = CleanupPhase::WaitingRetry;
            } else {
                status.failures.push(CleanupFailure {
                    session_id: self.key.0.clone(),
                    attempt: self.key.1.clone(),
                    first_error: message.clone(),
                    latest_error: message.clone(),
                    retry_epoch: self.attempted_epoch,
                    phase: CleanupPhase::WaitingRetry,
                });
            }
        });
        // The first failure closes admission, bounding retained histories by the
        // already-owned session set. No resolved failure record is discarded.
        let _ = self.coordinator.stop.send(true);
        loop {
            let requested = *self.coordinator.requests.borrow_and_update();
            if requested > self.attempted_epoch {
                self.attempted_epoch = requested;
                self.coordinator.status.send_modify(|status| {
                    if let Some(failure) = status.failures.iter_mut().find(|failure| {
                        failure.session_id == self.key.0 && failure.attempt == self.key.1
                    }) {
                        failure.retry_epoch = requested;
                        failure.phase = CleanupPhase::Retrying;
                    }
                });
                return;
            }
            if self.coordinator.requests.changed().await.is_err() {
                // A dropped Host is a stop request, not a cleanup acknowledgement.
                // Keep this session owned by its still-running host task.
                std::future::pending::<()>().await;
            }
        }
    }

    /// Called only after the concrete backend has joined every owned resource.
    pub(super) fn resolved(&mut self) {
        self.coordinator.status.send_modify(|status| {
            if let Some(failure) = status
                .failures
                .iter_mut()
                .find(|failure| failure.session_id == self.key.0 && failure.attempt == self.key.1)
            {
                failure.phase = CleanupPhase::Resolved;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settled_preflight_error_does_not_claim_pending_cleanup() {
        let (stop, stopped) = watch::channel(false);
        let (coordinator, _requests, status) = channel(stop);
        coordinator.settled("socket setup failed before admission");
        assert_eq!(
            status.borrow().first_error.as_deref(),
            Some("socket setup failed before admission")
        );
        assert!(!status.borrow().pending());
        assert_eq!(status.borrow().parked_error(0), None);
        assert!(!*stopped.borrow());

        coordinator.unresolved("owned child cleanup is unconfirmed");
        assert!(status.borrow().pending());
        assert_eq!(
            status.borrow().parked_error(0).as_deref(),
            Some("owned child cleanup is unconfirmed")
        );
        assert_eq!(
            status.borrow().first_error.as_deref(),
            Some("socket setup failed before admission")
        );
        assert!(*stopped.borrow());
    }
}
