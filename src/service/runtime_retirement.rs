//! Retained ownership for retirement; cancelling a waiter never cancels cleanup.
//! The process registry is an explicit debt owner, not a completion cache. Only
//! successfully joined cleanup removes an entry. Executor destruction is not a
//! supported way to retire a runtime; unresolved entries remain inspectable.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::JoinHandle;

pub(crate) type Cleanup =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RetirementStatus {
    Active,
    Retiring,
    Debt { detail: String },
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetirementRecord {
    pub id: u64,
    pub status: RetirementStatus,
}

enum Worker {
    Idle,
    Running(JoinHandle<Result<(), String>>),
    Complete(Result<(), String>),
}

pub(crate) struct Retirement {
    id: u64,
    external: AtomicUsize,
    executor: tokio::runtime::Handle,
    cleanup: Mutex<Cleanup>,
    status: watch::Sender<RetirementStatus>,
    supervisor: Mutex<Option<Arc<SupervisorTask>>>,
    worker: AsyncMutex<Worker>,
}

struct SupervisorTask {
    join: AsyncMutex<Option<JoinHandle<()>>>,
}

type Registry = Mutex<BTreeMap<u64, Arc<Retirement>>>;
static REGISTRY: OnceLock<Registry> = OnceLock::new();
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn registry() -> &'static Registry {
    REGISTRY.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) fn records() -> Vec<RetirementRecord> {
    lock(registry())
        .values()
        .map(|owner| RetirementRecord {
            id: owner.id,
            status: owner.status(),
        })
        .collect()
}

/// Wait only an actual retained original owner, never request or force
/// another retirement. False means the identified entry was absent.
pub(crate) async fn wait_for(id: u64) -> bool {
    let owner = { lock(registry()).get(&id).cloned() };
    let Some(owner) = owner else { return false };
    owner.wait_closed().await;
    true
}

/// Retry the same retained owner. Never creates a replacement runtime.
pub(crate) fn retry(id: u64) -> bool {
    let owner = lock(registry()).get(&id).cloned();
    owner.is_some_and(|owner| owner.start(true))
}

impl Retirement {
    pub(crate) fn new(cleanup: Cleanup) -> Result<Arc<Self>, String> {
        let executor = tokio::runtime::Handle::try_current()
            .map_err(|error| format!("retirement executor unavailable: {error}"))?;
        let mut id = NEXT_ID.load(Ordering::Relaxed);
        loop {
            let next = id.checked_add(1).ok_or("retirement identity exhausted")?;
            match NEXT_ID.compare_exchange_weak(id, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(observed) => id = observed,
            }
        }
        let (status, _) = watch::channel(RetirementStatus::Active);
        let owner = Arc::new(Self {
            id,
            external: AtomicUsize::new(1),
            executor,
            cleanup: Mutex::new(cleanup),
            status,
            supervisor: Mutex::new(None),
            worker: AsyncMutex::new(Worker::Idle),
        });
        lock(registry()).insert(id, owner.clone());
        Ok(owner)
    }

    fn replace_cleanup(&self, cleanup: Cleanup) -> Result<(), String> {
        let supervisor = lock(&self.supervisor);
        if supervisor.is_some() || self.status() != RetirementStatus::Active {
            return Err(
                "startup retirement was already requested; retained owner cannot be replaced"
                    .into(),
            );
        }
        *lock(&self.cleanup) = cleanup;
        Ok(())
    }

    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn status(&self) -> RetirementStatus {
        self.status.borrow().clone()
    }

    /// Wake original platform waits when admission closes, without claiming that
    /// any filesystem or Provider cleanup has finished.
    pub(crate) async fn wait_retiring(&self) {
        let mut status = self.status.subscribe();
        loop {
            if *status.borrow() != RetirementStatus::Active || status.changed().await.is_err() {
                return;
            }
        }
    }

    /// Linearize one synchronous admission/commit against Retiring publication.
    /// The action must not await, request retirement, or reacquire this watch lock.
    pub(crate) fn with_active_admission<T>(
        &self,
        action: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        let status = self.status.borrow();
        if *status != RetirementStatus::Active {
            return Err("original Provider is retiring".into());
        }
        let result = action();
        drop(status);
        result
    }

    pub(crate) fn add_external(&self) {
        // Safe handles cannot reach usize::MAX while allocating their Arcs.
        self.external.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn drop_external(self: &Arc<Self>) {
        if self.external.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.start(false);
        }
    }

    pub(crate) fn request(self: &Arc<Self>) {
        self.start(false);
    }

    fn start(self: &Arc<Self>, explicit_retry: bool) -> bool {
        let mut supervisor = lock(&self.supervisor);
        if let Some(task) = supervisor.as_ref() {
            let Ok(handle) = task.join.try_lock() else {
                return false;
            };
            if handle.as_ref().is_some_and(|handle| !handle.is_finished()) {
                return false;
            }
        }
        match self.status() {
            // A registry observer can retry debt, but cannot start retirement
            // of an Active constructor before its private guard hands off.
            RetirementStatus::Active if explicit_retry => return false,
            RetirementStatus::Closed => return false,
            RetirementStatus::Debt { .. } if !explicit_retry => return false,
            RetirementStatus::Active
            | RetirementStatus::Retiring
            | RetirementStatus::Debt { .. } => {}
        }
        self.status.send_replace(RetirementStatus::Retiring);
        let owner = self.clone();
        // Construct the guard before spawn: even an unpolled cancelled task
        // publishes debt. The registry still owns all actual resources.
        let task = Arc::new(SupervisorTask {
            join: AsyncMutex::new(None),
        });
        let guard = SupervisorGuard {
            owner: owner.clone(),
            completed: false,
        };
        let handle = self.executor.spawn(async move {
            owner.run(explicit_retry, guard).await;
        });
        // No reference to task is published to waiters until its handle is
        // stored; the fresh mutex cannot be contended here.
        *task.join.try_lock().expect("unpublished supervisor handle") = Some(handle);
        *supervisor = Some(task);
        true
    }

    async fn run(self: Arc<Self>, explicit_retry: bool, mut guard: SupervisorGuard) {
        let result = {
            let mut worker = self.worker.lock().await;
            if explicit_retry && matches!(&*worker, Worker::Complete(Err(_))) {
                *worker = Worker::Idle;
            }
            if matches!(&*worker, Worker::Idle) {
                let cleanup = lock(&self.cleanup).clone();
                // Invoking the callback inside the worker also catches panic
                // while constructing its future. Store before the first await.
                *worker = Worker::Running(self.executor.spawn(async move { cleanup().await }));
            }
            if let Worker::Running(task) = &mut *worker {
                let result = match task.await {
                    Ok(result) => result,
                    Err(error) => Err(format!("retirement cleanup worker failed: {error}")),
                };
                *worker = Worker::Complete(result);
            }
            match &*worker {
                Worker::Complete(result) => result.clone(),
                Worker::Idle | Worker::Running(_) => unreachable!("joined worker has no receipt"),
            }
        };
        match result {
            Ok(()) => {
                // This is after the stored worker has actually joined. Both
                // registry removal and Closed require real cleanup success.
                lock(registry()).remove(&self.id);
                self.status.send_replace(RetirementStatus::Closed);
            }
            Err(detail) => {
                self.status.send_replace(RetirementStatus::Debt { detail });
            }
        }
        guard.completed = true;
    }

    pub(crate) async fn wait_closed(self: &Arc<Self>) {
        let mut status = self.status.subscribe();
        loop {
            if *status.borrow_and_update() == RetirementStatus::Closed {
                let supervisor = lock(&self.supervisor).clone();
                if let Some(supervisor) = supervisor {
                    let mut handle = supervisor.join.lock().await;
                    if let Some(task) = handle.as_mut() {
                        // Retained by reference: cancelling this last join
                        // never detaches the supervisor.
                        if let Err(error) = task.await {
                            lock(registry()).insert(self.id, self.clone());
                            self.status.send_replace(RetirementStatus::Debt {
                                detail: format!("retirement supervisor join failed: {error}"),
                            });
                            *handle = None;
                            continue;
                        }
                        *handle = None;
                    }
                }
                // Another waiter may have recorded a failed supervisor join
                // while we waited for the same stored handle. Debt is never
                // converted to successful completion by an empty handle slot.
                if self.status() == RetirementStatus::Closed {
                    return;
                }
                continue;
            }
            // Registry retention keeps the sender alive on every debt path.
            // A channel error is never translated into successful retirement.
            if status.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    }
}

/// Owns the sole external handle while a Provider is being constructed.
/// Create before the first fallible/async operation that can acquire resources.
/// Its cleanup closure may capture a shared slot filled synchronously as each
/// actual resource is acquired. Drop requests the same retained owner; it never
/// detaches a cleanup task. Not Clone: construction has one handoff point.
pub(crate) struct StartupGuard {
    retirement: Option<Arc<Retirement>>,
}

impl StartupGuard {
    pub(crate) fn new(cleanup: Cleanup) -> Result<Self, String> {
        Ok(Self {
            retirement: Some(Retirement::new(cleanup)?),
        })
    }

    #[cfg(test)]
    pub(crate) fn id(&self) -> u64 {
        self.retirement
            .as_ref()
            .expect("startup owner exists until transfer")
            .id()
    }

    /// Install full runtime cleanup before spawning any runtime producers.
    /// Registry retries are debt-only, so the sole constructor handle cannot be
    /// externally started or replaced while this guard is Active.
    pub(crate) fn replace_cleanup(&mut self, cleanup: Cleanup) -> Result<(), String> {
        self.retirement
            .as_ref()
            .expect("startup owner exists until transfer")
            .replace_cleanup(cleanup)
    }

    /// Transfer exactly one external handle to ServiceRuntime. This does not
    /// mark the startup resources Closed, remove their registry entry, or run a
    /// second cleanup owner. The receiving runtime must balance Clone/Drop.
    pub(crate) fn into_runtime(mut self) -> Arc<Retirement> {
        self.retirement
            .take()
            .expect("startup owner transferred once")
    }
}

impl Drop for StartupGuard {
    fn drop(&mut self) {
        if let Some(owner) = self.retirement.take() {
            owner.drop_external();
        }
    }
}

struct SupervisorGuard {
    owner: Arc<Retirement>,
    completed: bool,
}

impl Drop for SupervisorGuard {
    fn drop(&mut self) {
        if !self.completed {
            lock(registry()).insert(self.owner.id, self.owner.clone());
            self.owner.status.send_replace(RetirementStatus::Debt {
                detail: "retirement supervisor ended; owned cleanup must be reconciled".into(),
            });
        }
    }
}

#[cfg(test)]
#[path = "runtime_retirement_tests.rs"]
mod tests;
