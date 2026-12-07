//! One retained launch per runtime. The roster owns the same resources a waiter uses.
use std::{
    io,
    sync::{Arc, Mutex},
};
use tokio::{
    sync::{Mutex as AsyncMutex, watch},
    task::JoinHandle,
    time::{Instant, timeout_at},
};

pub(super) type Original<T> = Arc<AsyncMutex<T>>;

pub(super) struct Roster<T>(Mutex<Option<Original<T>>>);

impl<T> Default for Roster<T> {
    fn default() -> Self {
        Self(Mutex::new(None))
    }
}

impl<T> Roster<T> {
    pub(super) fn park(&self, state: T) -> Result<Original<T>, &'static str> {
        self.park_with(|| state)
    }

    /// Construct owned work under the same lock that publishes the roster row.
    /// Rejoin cannot see a partially initialized original, and a busy roster
    /// does not invoke the factory.
    pub(super) fn park_with(
        &self,
        initialize: impl FnOnce() -> T,
    ) -> Result<Original<T>, &'static str> {
        let mut slot = self
            .0
            .lock()
            .map_err(|_| "Windows helper roster unavailable")?;
        if slot.is_some() {
            return Err("original Windows helper still retained");
        }
        let original = Arc::new(AsyncMutex::new(initialize()));
        *slot = Some(original.clone());
        Ok(original)
    }

    pub(super) fn original(&self) -> Result<Option<Original<T>>, &'static str> {
        Ok(self
            .0
            .lock()
            .map_err(|_| "Windows helper roster unavailable")?
            .clone())
    }

    pub(super) fn contains(&self, original: &Original<T>) -> Result<bool, &'static str> {
        Ok(self
            .original()?
            .is_some_and(|registered| Arc::ptr_eq(&registered, original)))
    }

    pub(super) fn release(&self, original: &Original<T>) -> Result<(), &'static str> {
        let mut slot = self
            .0
            .lock()
            .map_err(|_| "Windows helper roster unavailable")?;
        if slot
            .as_ref()
            .is_some_and(|registered| Arc::ptr_eq(registered, original))
        {
            *slot = None;
        }
        Ok(())
    }
}

/// The original blocking Shell request remains owned until its one result joins.
pub(super) struct RetainedElevation<T>(Option<JoinHandle<io::Result<T>>>);

impl<T> Default for RetainedElevation<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T: Send + 'static> RetainedElevation<T> {
    pub(super) fn park(
        &mut self,
        launch: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> io::Result<()> {
        if self.0.is_some() {
            return Err(io::Error::other(
                "original Windows elevation worker already retained",
            ));
        }
        self.0 = Some(tokio::task::spawn_blocking(launch));
        Ok(())
    }

    pub(super) fn pending(&self) -> bool {
        self.0.is_some()
    }

    pub(super) async fn finish(&mut self, deadline: Instant) -> io::Result<Option<T>> {
        let Some(worker) = self.0.as_mut() else {
            return Ok(None);
        };
        // Await by reference. A dropped or timed-out waiter leaves the exact
        // worker and its eventual process handle in the runtime roster.
        let result = timeout_at(deadline, worker)
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?;
        self.0 = None;
        result
            .map_err(|_| io::Error::other("original Windows elevation worker stopped"))?
            .map(Some)
    }
}

pub(super) fn startup_allowed(stopped: &watch::Receiver<bool>, deadline: Instant) -> bool {
    Instant::now() < deadline && !*stopped.borrow() && stopped.has_changed().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::{pending, poll_fn},
        task::Poll,
    };

    #[test]
    fn roster_publishes_only_initialized_original_and_skips_busy_factory() {
        let roster = Arc::new(Roster::default());
        let (enter, entered) = std::sync::mpsc::channel();
        let (resume, resumed) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let launch = roster.clone();
            let starting = scope.spawn(move || {
                launch
                    .park_with(|| {
                        enter.send(()).unwrap();
                        resumed.recv().unwrap();
                        17
                    })
                    .unwrap()
            });
            entered.recv().unwrap();
            // At the former publication seam, a rejoin must contend on the
            // roster lock instead of seeing an empty work owner.
            let fenced = matches!(
                roster.0.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            );
            resume.send(()).unwrap();
            let original = starting.join().unwrap();
            assert!(fenced, "roster was visible before initialization completed");
            let rejoined = roster.original().unwrap().unwrap();
            assert!(Arc::ptr_eq(&original, &rejoined));
            assert_eq!(*rejoined.try_lock().unwrap(), 17);
            assert!(
                roster
                    .park_with(|| panic!("busy roster launched a second original"))
                    .is_err()
            );
        });
    }

    #[tokio::test]
    async fn dropped_windows_launch_waiter_keeps_original_child_and_writer_for_retry() {
        struct Resources {
            child: Option<Box<u64>>,
            writer: Option<tokio::task::JoinHandle<u64>>,
        }
        let roster = Roster::default();
        let original = roster
            .park(Resources {
                child: None,
                writer: None,
            })
            .unwrap();
        let ptr = Arc::downgrade(&original);
        let (finish, released) = tokio::sync::oneshot::channel();
        let mut initiating = Box::pin(async move {
            let mut parked = original.lock().await;
            parked.child = Some(Box::new(7));
            parked.writer = Some(tokio::spawn(async { released.await.unwrap() }));
            pending::<()>().await;
        });
        poll_fn(|cx| {
            use std::future::Future;
            assert!(initiating.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        drop(initiating);

        let same = roster.original().unwrap().unwrap();
        assert!(Arc::ptr_eq(&ptr.upgrade().unwrap(), &same));
        assert!(roster.contains(&same).unwrap());
        assert!(
            roster
                .park(Resources {
                    child: None,
                    writer: None
                })
                .is_err()
        );
        let mut parked = same.lock().await;
        assert_eq!(parked.child.take().map(|child| *child), Some(7));
        finish.send(11).unwrap();
        assert_eq!(parked.writer.as_mut().unwrap().await.unwrap(), 11);
        parked.writer = None;
        roster.release(&same).unwrap();
        assert!(!roster.contains(&same).unwrap());
    }

    #[tokio::test]
    async fn stopped_elevation_rejoins_the_late_parked_handle_without_startup() {
        let roster = Roster::default();
        let original = roster.park(RetainedElevation::default()).unwrap();
        let (stop, stopped) = watch::channel(false);
        let (finish_shell, shell_wait) = std::sync::mpsc::channel();
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        {
            let mut parked = original.lock().await;
            parked
                .park(move || shell_wait.recv().map_err(io::Error::other))
                .unwrap();
            let mut initiating = Box::pin(parked.finish(deadline));
            poll_fn(|cx| {
                use std::future::Future;
                assert!(initiating.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            drop(initiating);
            assert_eq!(
                parked.finish(Instant::now()).await.unwrap_err().kind(),
                io::ErrorKind::TimedOut
            );
            assert!(parked.pending());
        }
        drop(original);
        stop.send_replace(true);
        finish_shell.send(19_u64).unwrap();

        let same = roster.original().unwrap().unwrap();
        let mut parked = same.lock().await;
        let returned = parked.finish(deadline).await.unwrap();
        let mut startup_writes = Vec::new();
        if startup_allowed(&stopped, deadline) {
            startup_writes.push(returned);
        }
        assert_eq!(returned, Some(19));
        assert!(startup_writes.is_empty());
        assert_eq!(parked.finish(deadline).await.unwrap(), None);
        assert!(!parked.pending());
        roster.release(&same).unwrap();
    }
}
