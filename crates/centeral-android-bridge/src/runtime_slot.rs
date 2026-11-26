//! Wait for an in-progress lifecycle lease before capturing a request context.

use std::sync::{Mutex, MutexGuard};

/// Call without holding either mutex. Keep the returned slot guard only while
/// capturing context; release it before executing or waiting for the request.
pub(crate) fn lock_for_request<'a, T>(
    slot: &'a Mutex<Option<T>>,
    lifecycle: &Mutex<()>,
) -> Result<MutexGuard<'a, Option<T>>, &'static str> {
    let guard = slot
        .lock()
        .map_err(|_| "mobile provider lock is unavailable")?;
    if guard.is_some() {
        return Ok(guard);
    }
    // A lifecycle lease temporarily removes the runtime. Never wait for that
    // lease while holding the slot it needs to restore on completion.
    drop(guard);
    let lifecycle_guard = lifecycle
        .lock()
        .map_err(|_| "mobile lifecycle lock is unavailable")?;
    let guard = slot
        .lock()
        .map_err(|_| "mobile provider lock is unavailable")?;
    drop(lifecycle_guard);
    // A genuinely uninitialized or failed runtime remains absent. The caller
    // retains its existing error and never retries an entered request.
    Ok(guard)
}

#[cfg(test)]
mod tests {
    use super::lock_for_request;
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::Duration;

    #[test]
    fn request_waits_for_leased_runtime_to_be_restored() {
        let slot = Arc::new(Mutex::new(Some(41)));
        let lifecycle = Arc::new(Mutex::new(()));
        let lease = lifecycle.lock().unwrap();
        let runtime = slot.lock().unwrap().take().unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let worker = {
            let slot = Arc::clone(&slot);
            let lifecycle = Arc::clone(&lifecycle);
            thread::spawn(move || {
                started_tx.send(()).unwrap();
                let captured = *lock_for_request(&slot, &lifecycle).unwrap();
                result_tx.send(captured).unwrap();
            })
        };
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let before_restore = result_rx.recv_timeout(Duration::from_millis(250));
        *slot.lock().unwrap() = Some(runtime);
        drop(lease);
        let after_restore = result_rx.recv_timeout(Duration::from_secs(5));
        worker.join().unwrap();
        assert!(matches!(
            before_restore,
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        assert_eq!(after_restore.unwrap(), Some(41));
    }

    #[test]
    fn existing_runtime_does_not_wait_for_lifecycle() {
        let slot = Arc::new(Mutex::new(Some(17)));
        let lifecycle = Arc::new(Mutex::new(()));
        let lease = lifecycle.lock().unwrap();
        let (result_tx, result_rx) = mpsc::channel();
        let worker = {
            let slot = Arc::clone(&slot);
            let lifecycle = Arc::clone(&lifecycle);
            thread::spawn(move || {
                let captured = *lock_for_request(&slot, &lifecycle).unwrap();
                result_tx.send(captured).unwrap();
            })
        };
        let result = result_rx.recv_timeout(Duration::from_secs(5));
        drop(lease);
        worker.join().unwrap();
        assert_eq!(result.unwrap(), Some(17));
    }

    #[test]
    fn absent_runtime_is_not_created_or_hidden() {
        let slot = Mutex::<Option<u8>>::new(None);
        let lifecycle = Mutex::new(());
        let guard = lock_for_request(&slot, &lifecycle).unwrap();
        assert!(guard.is_none());
        assert!(lifecycle.try_lock().is_ok());
    }

    #[test]
    fn lifecycle_is_released_before_request_execution() {
        let slot = Mutex::<Option<u8>>::new(None);
        let lifecycle = Mutex::new(());
        let guard = lock_for_request(&slot, &lifecycle).unwrap();
        let lifecycle_guard = lifecycle.try_lock().expect("request retained lifecycle");
        assert!(
            slot.try_lock().is_err(),
            "context capture lost its slot guard"
        );
        drop(guard);
        assert!(slot.try_lock().is_ok());
        drop(lifecycle_guard);
    }
}
