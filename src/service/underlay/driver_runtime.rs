//! Actual retained UDX coverage and protected resolver aggregate for the Provider driver.
//! No runtime is created here: the service passes its original Swarm RuntimeHandle.
#![forbid(unsafe_code)]

use super::{
    broker_adapters::BrokerAdapters, helper_broker::HelperBroker, underlay_wire::LeaseBinding,
};
use super::{resolver_adapter::ProtectedResolverAdapter, underlay_dns_discovery::DnsPolicyLease};
use centeral_sdk::vpn::ClientConfiguration;
use libudx::{RuntimeHandle, UdxRuntime, UnderlayCoverageAttempt, UnderlayPolicy};
use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Mutex as AsyncMutex, oneshot, watch};
use tokio::task::JoinHandle;

type SavedPrepare = Result<(), (io::ErrorKind, String)>;
#[derive(Default)]
struct PrepareJob {
    task: Option<JoinHandle<SavedPrepare>>,
    result: Option<SavedPrepare>,
    worker_panicked: bool,
    broker: Option<Arc<HelperBroker>>,
}

#[derive(Default)]
struct DnsMonitorJob {
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
    failure: Option<String>,
}

impl DnsMonitorJob {
    async fn stop_and_join(&mut self) -> io::Result<()> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.as_mut() {
            let result = task.await;
            // No await separates the physical join from consuming its handle.
            self.task = None;
            if let Err(error) = result {
                self.failure = Some(format!("DNS coverage monitor failed: {error}"));
            }
        }
        match &self.failure {
            Some(error) => Err(io::Error::other(error.clone())),
            None => Ok(()),
        }
    }
}

impl Drop for DnsMonitorJob {
    fn drop(&mut self) {
        // An unexpected owner drop requests stop, but is never a join receipt.
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

// Construct before spawn so cancellation before the worker's first poll also
// closes admission. Only a Weak owner survives between watch notifications.
struct DnsMonitorLifetime(std::sync::Weak<RuntimeCoverage>);
impl Drop for DnsMonitorLifetime {
    fn drop(&mut self) {
        if let Some(owner) = self.0.upgrade() {
            owner.revoke();
        }
    }
}

async fn monitor_dns_policy(
    mut revoked: watch::Receiver<bool>,
    mut stop: oneshot::Receiver<()>,
    revoke: impl Fn(),
) {
    loop {
        let already_revoked = *revoked.borrow();
        if already_revoked || revoked.has_changed().is_err() {
            revoke();
            return;
        }
        tokio::select! {
            biased;
            changed = revoked.changed() => {
                if changed.is_err() {
                    revoke();
                    return;
                }
            }
            _ = &mut stop => return,
        }
    }
}

fn dns_policy_live(policy: &DnsPolicyLease) -> bool {
    let revoked = policy.revoked();
    let already_revoked = *revoked.borrow();
    !already_revoked && revoked.has_changed().is_ok() && policy.is_current()
}

struct BoundPolicy {
    policy: Arc<UnderlayPolicy>,
    resolver: Arc<ProtectedResolverAdapter>,
    broker: Arc<HelperBroker>,
}

/// Retained by the concrete driver through every partial protection and cleanup.
/// A dropped waiter cannot change the selected policy or create another resolver.
pub(crate) struct RuntimeCoverage {
    runtime: UdxRuntime,
    binding: LeaseBinding,
    configuration: ClientConfiguration,
    dns_policy: DnsPolicyLease,
    receipt_timeout: Duration,
    state: Mutex<Option<Arc<BoundPolicy>>>,
    operation: AsyncMutex<()>,
    prepare_job: AsyncMutex<PrepareJob>,
    dns_monitor: AsyncMutex<DnsMonitorJob>,
    stopping: AtomicBool,
    released: AtomicBool,
}

impl RuntimeCoverage {
    pub fn new(
        original_runtime: Arc<RuntimeHandle>,
        binding: LeaseBinding,
        configuration: ClientConfiguration,
        dns_policy: DnsPolicyLease,
        receipt_timeout: Duration,
    ) -> io::Result<Self> {
        if !binding.is_valid()
            || configuration
                .digest()
                .map_err(|_| invalid("Invalid client configuration"))?
                != binding.config_digest
        {
            return Err(invalid("Underlay configuration binding mismatch"));
        }
        if !dns_policy_live(&dns_policy) {
            return Err(invalid("Discovered DNS policy is revoked or unavailable"));
        }
        if receipt_timeout.is_zero() || receipt_timeout > Duration::from_secs(30) {
            return Err(invalid("Invalid helper receipt deadline"));
        }
        Ok(Self {
            runtime: UdxRuntime::shared(original_runtime),
            binding,
            configuration,
            dns_policy,
            receipt_timeout,
            state: Mutex::new(None),
            operation: AsyncMutex::new(()),
            prepare_job: AsyncMutex::new(PrepareJob::default()),
            stopping: AtomicBool::new(false),
            released: AtomicBool::new(false),
            dns_monitor: AsyncMutex::new(DnsMonitorJob::default()),
        })
    }

    /// The Driver uses this exact lease only after authenticating its helper's
    /// OwnedClientLink. Registration receipts remain Driver-owned through cleanup.
    pub fn dns_policy_lease(&self) -> DnsPolicyLease {
        self.dns_policy.clone()
    }

    async fn ensure_dns_monitor(self: &Arc<Self>) -> io::Result<()> {
        let mut monitor = self.dns_monitor.lock().await;
        if self.stopping.load(Ordering::Acquire) || !dns_policy_live(&self.dns_policy) {
            self.revoke();
            return Err(invalid("DNS policy revoked before coverage monitoring"));
        }
        if monitor.failure.is_some() {
            self.revoke();
            return Err(invalid("DNS coverage monitor previously failed"));
        }
        if monitor.task.as_ref().is_some_and(JoinHandle::is_finished) {
            monitor.stop_and_join().await?;
            self.revoke();
            return Err(invalid("DNS coverage monitor ended before preparation"));
        }
        if monitor.task.is_none() {
            let (stop, stopped) = oneshot::channel();
            let weak = Arc::downgrade(self);
            let lifetime = DnsMonitorLifetime(weak.clone());
            let revoked = self.dns_policy.revoked();
            monitor.stop = Some(stop);
            // No await after spawn until its handle is retained by this owner.
            monitor.task = Some(tokio::spawn(async move {
                let _lifetime = lifetime;
                monitor_dns_policy(revoked, stopped, move || {
                    if let Some(owner) = weak.upgrade() {
                        owner.revoke();
                    }
                })
                .await;
            }));
        }
        Ok(())
    }

    async fn stop_and_join_dns_monitor(&self) -> io::Result<()> {
        self.dns_monitor.lock().await.stop_and_join().await
    }

    fn bound(&self) -> io::Result<Option<Arc<BoundPolicy>>> {
        self.state
            .lock()
            .map(|state| state.clone())
            .map_err(|_| invalid("Coverage state poisoned"))
    }

    /// Caller supplies the broker from the actual authenticated helper attachment
    /// and exact allocator PolicyOffer. This enters no replacement UDX runtime.
    pub async fn prepare(self: &Arc<Self>, broker: Arc<HelperBroker>) -> io::Result<()> {
        if self.stopping.load(Ordering::Acquire)
            || self.released.load(Ordering::Acquire)
            || !dns_policy_live(&self.dns_policy)
            || broker.binding() != &self.binding
        {
            return Err(invalid("Underlay preparation changed or stopped"));
        }
        if self
            .bound()?
            .is_some_and(|bound| !Arc::ptr_eq(&bound.broker, &broker))
        {
            return Err(invalid("Cannot replace the original preparation broker"));
        }
        self.ensure_dns_monitor().await?;
        let mut job = self.prepare_job.lock().await;
        if self.stopping.load(Ordering::Acquire)
            || job
                .broker
                .as_ref()
                .is_some_and(|original| !Arc::ptr_eq(original, &broker))
        {
            return Err(invalid(
                "Preparation owner changed or stopped while waiting",
            ));
        }
        if job.task.is_none() && job.result.is_none() {
            job.broker = Some(broker.clone());
            let owner = self.clone();
            job.task = Some(tokio::spawn(async move {
                owner
                    .prepare_inner(broker)
                    .await
                    .map_err(|error| (error.kind(), error.to_string()))
            }));
        }
        Self::join_prepare_job(&mut job).await?;
        if !self.is_ready() {
            self.revoke();
            return Err(invalid(
                "Underlay or DNS policy revoked before returning readiness",
            ));
        }
        Ok(())
    }

    async fn join_prepare_job(job: &mut PrepareJob) -> io::Result<()> {
        if let Some(task) = job.task.as_mut() {
            let result = match task.await {
                Ok(result) => result,
                Err(error) => {
                    job.worker_panicked = true;
                    Err((
                        io::ErrorKind::Other,
                        format!("Retained preparation worker failed: {error}"),
                    ))
                }
            };
            job.task = None;
            job.result = Some(result);
        }
        match job.result.as_ref() {
            Some(Err((kind, message))) => Err(io::Error::new(*kind, message.clone())),
            _ => Ok(()),
        }
    }

    async fn join_preparation_for_cleanup(&self) -> io::Result<()> {
        let mut job = self.prepare_job.lock().await;
        let result = Self::join_prepare_job(&mut job).await;
        // A normal failed preparation still has known retained partial owners.
        // Panic is distinct: do not claim its nested operation completed.
        if job.worker_panicked {
            return result;
        }
        Ok(())
    }

    async fn prepare_inner(&self, broker: Arc<HelperBroker>) -> io::Result<()> {
        let _operation = self.operation.lock().await;
        if self.stopping.load(Ordering::Acquire)
            || self.released.load(Ordering::Acquire)
            || !dns_policy_live(&self.dns_policy)
        {
            self.revoke();
            return Err(invalid("Underlay admission is closed"));
        }
        if broker.binding() != &self.binding {
            return Err(invalid("Helper broker belongs to another underlay lease"));
        }
        self.configuration
            .validate()
            .map_err(|_| invalid("Client configuration is no longer valid"))?;
        let bound = match self.bound()? {
            Some(bound) => {
                if !Arc::ptr_eq(&bound.broker, &broker) {
                    return Err(invalid("Cannot replace the original helper broker"));
                }
                bound
            }
            None => {
                // Reject pre-existing coverage rather than claiming its numeric epoch.
                if self.runtime.recover_underlay().is_some() {
                    return Err(invalid(
                        "Original runtime already retains another underlay policy",
                    ));
                }
                let adapters = Arc::new(BrokerAdapters::new(broker.clone(), self.receipt_timeout)?);
                let resolver = Arc::new(ProtectedResolverAdapter::new(
                    self.dns_policy.policy().clone(),
                    adapters.clone(),
                    self.dns_policy.revoked(),
                )?);
                let policy = Arc::new(UnderlayPolicy::new(
                    self.binding.underlay_epoch,
                    adapters,
                    Some(resolver.clone()),
                ));
                let bound = Arc::new(BoundPolicy {
                    policy,
                    resolver,
                    broker,
                });
                *self
                    .state
                    .lock()
                    .map_err(|_| invalid("Coverage state poisoned"))? = Some(bound.clone());
                bound
            }
        };
        if self.stopping.load(Ordering::Acquire) || !dns_policy_live(&self.dns_policy) {
            self.revoke();
            bound.resolver.stop();
            return Err(invalid("Underlay stopped before protection dispatch"));
        }
        // Runtime retains its policy and every entered mutation if this waiter is
        // cancelled. All later recovery is constrained to this exact Arc policy.
        let attempt = self.runtime.prepare_underlay(bound.policy.clone()).await?;
        match attempt {
            UnderlayCoverageAttempt::Ready(lease)
                if !self.stopping.load(Ordering::Acquire)
                    && dns_policy_live(&self.dns_policy)
                    && lease.is_ready()
                    && broker_live(&bound.broker) =>
            {
                Ok(())
            }
            UnderlayCoverageAttempt::Ready(lease) => {
                lease.revoke();
                Err(invalid("Underlay revoked before readiness publication"))
            }
            UnderlayCoverageAttempt::Incomplete { error, .. } => Err(error),
            _ => Err(invalid("Unsupported underlay coverage result")),
        }
    }

    pub fn is_ready(&self) -> bool {
        if self.stopping.load(Ordering::Acquire)
            || self.released.load(Ordering::Acquire)
            || !dns_policy_live(&self.dns_policy)
        {
            return false;
        }
        let Ok(Some(bound)) = self.bound() else {
            return false;
        };
        if !broker_live(&bound.broker) {
            return false;
        }
        self.runtime
            .recover_underlay_for(&bound.policy)
            .is_some_and(|lease| lease.is_ready())
    }

    /// Synchronous permanent revocation, including a prepare still in progress.
    /// It does not restore marks, close routes or claim successful cleanup.
    pub fn revoke(&self) {
        self.stopping.store(true, Ordering::Release);
        if let Ok(Some(bound)) = self.bound() {
            bound.resolver.stop();
            if let Some(lease) = self.runtime.recover_underlay_for(&bound.policy) {
                lease.revoke();
            }
        }
    }

    /// Stop independent DNS I/O and retire its sockets while still protected.
    /// The driver must keep its helper channel alive until this returns true.
    pub async fn close_resolver(&self) -> io::Result<bool> {
        self.revoke();
        self.stop_and_join_dns_monitor().await?;
        self.join_preparation_for_cleanup().await?;
        let _operation = self.operation.lock().await;
        match self.bound()? {
            Some(bound) => bound.resolver.shutdown().await,
            None => Ok(true),
        }
    }

    /// Only the concrete driver calls this after the authenticated helper reports
    /// its own route/DNS policy removed. Every socket callback independently checks
    /// that receipt before restoring a live transport mark.
    pub async fn release_after_routes(&self) -> io::Result<bool> {
        self.revoke();
        self.stop_and_join_dns_monitor().await?;
        self.join_preparation_for_cleanup().await?;
        let _operation = self.operation.lock().await;
        if self.released.load(Ordering::Acquire) {
            return Ok(true);
        }
        let Some(bound) = self.bound()? else {
            self.released.store(true, Ordering::Release);
            return Ok(true);
        };
        let receipt = *bound.broker.cleanup_status().borrow();
        if !receipt.routes_removed || !receipt.dns_removed {
            return Ok(false);
        }
        if !bound.resolver.shutdown().await? {
            return Ok(false);
        }
        if let Some(mut lease) = self.runtime.recover_underlay_for(&bound.policy)
            && !lease.release().await?
        {
            return Ok(false);
        }
        // No policy is also legitimate when protection never dispatched, or its
        // prior cancellation-safe release already completed. Never recover a
        // different retained policy to manufacture a closure receipt.
        self.released.store(true, Ordering::Release);
        Ok(true)
    }
}

impl Drop for RuntimeCoverage {
    fn drop(&mut self) {
        // Closing admission is synchronous. Runtime/helper ownership is retained
        // elsewhere; Drop cannot claim asynchronous monitor or mark cleanup.
        self.revoke();
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::other(message)
}

fn broker_live(broker: &HelperBroker) -> bool {
    let revoked = broker.revoked();
    // Verification can revoke the same watch; release its read guard first.
    let already_revoked = *revoked.borrow();
    !already_revoked && revoked.has_changed().is_ok() && broker.verify_active_marks().is_ok()
}

#[cfg(test)]
mod dns_monitor_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[tokio::test]
    async fn changed_policy_revokes_before_monitor_join_returns() {
        use std::future::Future;
        let (changed, revoked) = watch::channel(false);
        let (stop, stopped) = oneshot::channel();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let mut watching = Box::pin(monitor_dns_policy(revoked, stopped, move || {
            observed.fetch_add(1, Ordering::SeqCst);
        }));
        assert!(
            std::future::poll_fn(|context| {
                std::task::Poll::Ready(watching.as_mut().poll(context))
            })
            .await
            .is_pending()
        );
        let mut owner = DnsMonitorJob {
            stop: Some(stop),
            task: Some(tokio::spawn(watching)),
            failure: None,
        };
        changed.send_replace(true);
        owner.stop_and_join().await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(owner.task.is_none());
        owner.stop_and_join().await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn closed_policy_watch_revokes_even_when_last_value_was_false() {
        let (changed, revoked) = watch::channel(false);
        let (_stop, stopped) = oneshot::channel();
        let calls = AtomicUsize::new(0);
        drop(changed);
        monitor_dns_policy(revoked, stopped, || {
            calls.fetch_add(1, Ordering::SeqCst);
        })
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn initially_revoked_policy_cannot_wait_for_another_change() {
        let (_changed, revoked) = watch::channel(true);
        let (_stop, stopped) = oneshot::channel();
        let calls = AtomicUsize::new(0);
        monitor_dns_policy(revoked, stopped, || {
            calls.fetch_add(1, Ordering::SeqCst);
        })
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn canceled_cleanup_wait_keeps_exact_monitor_until_actual_join() {
        use std::future::Future;
        let (stop, stopped) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let finished = Arc::new(AtomicBool::new(false));
        let finished_in_task = finished.clone();
        let mut owner = DnsMonitorJob {
            stop: Some(stop),
            task: Some(tokio::spawn(async move {
                let _ = stopped.await;
                // Dropping the test's sender also releases this task on a failed
                // assertion; no blocking worker or detached wait is introduced.
                let _ = released.await;
                finished_in_task.store(true, Ordering::SeqCst);
            })),
            failure: None,
        };
        {
            let mut joining = Box::pin(owner.stop_and_join());
            assert!(
                std::future::poll_fn(|context| {
                    std::task::Poll::Ready(joining.as_mut().poll(context))
                })
                .await
                .is_pending()
            );
        }
        assert!(owner.task.is_some());
        assert!(!finished.load(Ordering::SeqCst));
        release.send(()).unwrap();
        owner.stop_and_join().await.unwrap();
        assert!(finished.load(Ordering::SeqCst));
        assert!(owner.task.is_none());
    }
}
