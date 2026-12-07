//! A bind operation remains owned until its actual task joins. In particular,
//! cancelling a caller while SDK endpoint rename is in flight cannot cancel the
//! bind future and strand a published endpoint without its Server Drop owner.
use std::future::Future;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

enum State<T> {
    Idle,
    Running(JoinHandle<Result<T, String>>),
    Ready(T),
    BindFailed(String),
    WorkerFailed(String),
    Transferred,
    Closed,
}

pub(super) struct OwnedBind<T> {
    state: Mutex<State<T>>,
}

impl<T> Default for OwnedBind<T> {
    fn default() -> Self {
        Self {
            state: Mutex::new(State::Idle),
        }
    }
}

impl<T: Send + 'static> OwnedBind<T> {
    /// Called only after the containing runtime retirement owner is installed.
    /// Start and store have no await between them. An independently polled
    /// caller cannot cancel this already-owned task by dropping `take`.
    pub(super) fn start(
        &self,
        binding: impl Future<Output = Result<T, String>> + Send + 'static,
    ) -> Result<(), String> {
        let mut state = self
            .state
            .try_lock()
            .map_err(|_| "IPC bind ownership is already in use".to_owned())?;
        if !matches!(*state, State::Idle) {
            return Err("IPC bind has already been started or retired".into());
        }
        *state = State::Running(tokio::spawn(binding));
        Ok(())
    }

    async fn settle(state: &mut State<T>) {
        if let State::Running(task) = state {
            // Await by reference; cancelled take/close retains the same task.
            *state = match task.await {
                Ok(Ok(value)) => State::Ready(value),
                Ok(Err(error)) => State::BindFailed(error),
                Err(error) => State::WorkerFailed(format!(
                    "IPC bind worker failed; endpoint ownership is unresolved: {error}"
                )),
            };
        }
    }

    pub(super) async fn take(&self) -> Result<T, String> {
        let mut state = self.state.lock().await;
        Self::settle(&mut state).await;
        match &*state {
            State::Ready(_) => {
                match std::mem::replace(&mut *state, State::Transferred) {
                    State::Ready(value) => Ok(value),
                    retained => {
                        // Keep any unexpected original task/value owned. Absence
                        // of the expected receipt cannot authorize a transfer.
                        *state = retained;
                        Err("IPC bind has no transferable completion receipt".into())
                    }
                }
            }
            State::BindFailed(error) | State::WorkerFailed(error) => Err(error.clone()),
            State::Idle => Err("IPC bind was not started".into()),
            State::Transferred => Err("IPC server ownership was already transferred".into()),
            State::Closed => Err("IPC binding was retired".into()),
            State::Running(_) => Err("IPC bind worker has no completion receipt".into()),
        }
    }

    /// Join an abandoned startup bind and drop the actual untransferred Server.
    /// No endpoint absence inference, fabricated Server, or direct path unlink.
    /// A normal bind error is a completed task with no Server. A task panic is
    /// unresolved ownership and remains a sticky error for runtime debt reporting.
    pub(super) async fn close(&self) -> Result<(), String> {
        let mut state = self.state.lock().await;
        Self::settle(&mut state).await;
        match &*state {
            State::WorkerFailed(error) => Err(error.clone()),
            State::Ready(_) | State::Idle => {
                drop(std::mem::replace(&mut *state, State::Closed));
                Ok(())
            }
            State::BindFailed(_) | State::Transferred | State::Closed => Ok(()),
            State::Running(_) => Err("IPC bind worker has no completion receipt".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use std::time::Duration;
    use tokio::sync::Notify;

    struct DropReceipt(Arc<AtomicUsize>);
    impl Drop for DropReceipt {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn cancelled_take_and_close_retain_one_actual_bind_result_until_join() {
        let binding = Arc::new(OwnedBind::default());
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let dropped = Arc::new(AtomicUsize::new(0));
        binding
            .start({
                let entered = entered.clone();
                let release = release.clone();
                let dropped = dropped.clone();
                async move {
                    let value = DropReceipt(dropped);
                    entered.notify_one();
                    release.notified().await;
                    Ok(value)
                }
            })
            .unwrap();
        entered.notified().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(10), binding.take())
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(10), binding.close())
                .await
                .is_err()
        );
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), binding.close())
            .await
            .unwrap()
            .unwrap();
        binding.close().await.unwrap();
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert!(binding.take().await.is_err());
    }

    #[tokio::test]
    async fn bind_worker_panic_stays_unresolved_and_cannot_start_replacement() {
        let binding = OwnedBind::<()>::default();
        binding
            .start(async { panic!("injected bind worker panic") })
            .unwrap();
        let error = binding.take().await.unwrap_err();
        assert!(error.contains("endpoint ownership is unresolved"));
        assert_eq!(binding.close().await.unwrap_err(), error);
        assert_eq!(binding.close().await.unwrap_err(), error);
        assert!(binding.start(async { Ok(()) }).is_err());
    }
}
