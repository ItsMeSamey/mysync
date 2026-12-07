#![forbid(unsafe_code)]

use ashpd::desktop::{
    Session, SessionPortal, remote_desktop::RemoteDesktop, screencast::Screencast,
};
use futures::StreamExt;
use std::{fmt, sync::Arc};
use tokio::sync::{oneshot, watch};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortalState {
    Active,
    Closed,
    ConnectionLost,
    ObserverStopped,
}

/// Input access belongs only to the same explicitly consented RemoteDesktop session.
#[derive(Clone)]
pub struct PortalControl {
    pub remote: Arc<RemoteDesktop>,
    pub session: Arc<Session<RemoteDesktop>>,
}

/// Retain the concrete portal owner through failed Close and cancelled observer joins.
#[derive(Clone)]
pub enum PortalSession {
    ScreenCast(Arc<Session<Screencast>>),
    RemoteDesktop(PortalControl),
}

impl PortalSession {
    pub async fn close(&self) -> ashpd::Result<()> {
        match self {
            Self::ScreenCast(session) => session.close().await,
            Self::RemoteDesktop(control) => control.session.close().await,
        }
    }

    pub async fn observe(&self) -> Result<PortalObserver, String> {
        match self {
            Self::ScreenCast(session) => PortalObserver::start(session.clone()).await,
            Self::RemoteDesktop(control) => PortalObserver::start(control.session.clone()).await,
        }
    }

    pub fn control(&self) -> Option<&PortalControl> {
        match self {
            Self::ScreenCast(_) => None,
            Self::RemoteDesktop(control) => Some(control),
        }
    }
}

/// Subscribed before Start. This owns its task; ordinary shutdown always joins it.
pub struct PortalObserver {
    state: watch::Receiver<PortalState>,
    stop: watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl PortalObserver {
    pub async fn start<T: SessionPortal + Send + Sync + 'static>(
        session: Arc<Session<T>>,
    ) -> Result<Self, String> {
        let (state_tx, state) = watch::channel(PortalState::Active);
        let (stop, mut stop_rx) = watch::channel(false);
        let (ready_tx, ready_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let closed = match session.receive_closed().await {
                Ok(closed) => closed,
                Err(error) => {
                    let _ = ready_tx.send(Err(format!("Observe sharing permission: {error}")));
                    return;
                }
            };
            let mut closed = std::pin::pin!(closed);
            if ready_tx.send(Ok(())).is_err() {
                return;
            }
            tokio::select! {
                biased;
                _ = stop_rx.changed() => {
                    let _ = state_tx.send(PortalState::ObserverStopped);
                }
                event = closed.next() => {
                    let state = if event.is_some() { PortalState::Closed } else { PortalState::ConnectionLost };
                    let _ = state_tx.send(state);
                }
            }
        });
        let mut observer = Self {
            state,
            stop,
            task: Some(task),
        };
        match ready_rx.await {
            Ok(Ok(())) => Ok(observer),
            Ok(Err(error)) => {
                observer.shutdown().await?;
                Err(error)
            }
            Err(_) => {
                observer.shutdown().await?;
                Err("Sharing permission observer stopped before readiness".into())
            }
        }
    }

    pub fn state(&self) -> PortalState {
        let state = *self.state.borrow();
        if state == PortalState::Active && self.state.has_changed().is_err() {
            PortalState::ObserverStopped
        } else {
            state
        }
    }

    pub fn changes(&self) -> watch::Receiver<PortalState> {
        self.state.clone()
    }

    pub async fn shutdown(&mut self) -> Result<(), String> {
        let _ = self.stop.send(true);
        if let Some(task) = self.task.as_mut() {
            let result = task.await;
            self.task.take();
            result.map_err(|error| format!("Join sharing permission observer: {error}"))?;
        }
        Ok(())
    }
}

impl Drop for PortalObserver {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        if let Some(task) = self.task.take() {
            // Emergency future-drop path cannot await. Normal coordinator shutdown joins first.
            task.abort();
        }
    }
}

struct PendingClose {
    session: PortalSession,
    observer: Option<PortalObserver>,
    closed: bool,
}

/// A failed picker can still own a portal if Close failed. The coordinator must retain this error.
#[must_use = "Retain and resolve pending_close when portal cleanup failed"]
pub struct SelectionError {
    pub message: String,
    pending_close: Option<PendingClose>,
}

impl SelectionError {
    pub fn pending(
        message: String,
        session: PortalSession,
        observer: Option<PortalObserver>,
    ) -> Self {
        Self {
            message,
            pending_close: Some(PendingClose {
                session,
                observer,
                closed: false,
            }),
        }
    }

    pub fn needs_close(&self) -> bool {
        self.pending_close.is_some()
    }

    pub async fn close_pending(&mut self) -> Result<(), String> {
        let Some(pending) = &mut self.pending_close else {
            return Ok(());
        };
        pending.closed |= pending
            .observer
            .as_ref()
            .is_some_and(|observer| observer.state() == PortalState::Closed);
        if !pending.closed {
            pending
                .session
                .close()
                .await
                .map_err(|error| format!("Close cancelled sharing session: {error}"))?;
            pending.closed = true;
        }
        if let Some(observer) = &mut pending.observer {
            observer.shutdown().await?;
        }
        self.pending_close = None;
        Ok(())
    }
}

impl From<String> for SelectionError {
    fn from(message: String) -> Self {
        Self {
            message,
            pending_close: None,
        }
    }
}

impl fmt::Display for SelectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl fmt::Debug for SelectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SelectionError")
            .field("message", &self.message)
            .field("needs_close", &self.needs_close())
            .finish()
    }
}

impl std::error::Error for SelectionError {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    #[tokio::test]
    async fn cancelled_shutdown_retains_task_until_retry_joins_it() {
        let (_state_tx, state) = watch::channel(PortalState::Active);
        let (stop, _stop_rx) = watch::channel(false);
        let (release, released) = oneshot::channel();
        let completed = Arc::new(AtomicBool::new(false));
        let worker_completed = completed.clone();
        let task = tokio::spawn(async move {
            released.await.expect("release owned observer worker");
            worker_completed.store(true, Ordering::Release);
        });
        let mut observer = PortalObserver {
            state,
            stop,
            task: Some(task),
        };

        assert!(
            tokio::time::timeout(Duration::from_millis(1), observer.shutdown())
                .await
                .is_err()
        );
        assert!(observer.task.is_some());
        assert!(!completed.load(Ordering::Acquire));
        release.send(()).expect("observer still owns receiver");
        observer.shutdown().await.unwrap();
        assert!(completed.load(Ordering::Acquire));
        assert!(observer.task.is_none());
        observer.shutdown().await.unwrap();
    }
}
