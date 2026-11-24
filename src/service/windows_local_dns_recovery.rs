//! Local user-authorized NRPT recovery owned by the original ServiceRuntime.
use super::{
    CenteralService, ServiceRuntime,
    runtime_retirement::{Retirement, RetirementStatus},
    windows_adapter_launch_roster::{Original, Roster},
};
use centeral_vpn::{
    windows_adapter_elevated_bootstrap::{PendingElevatedBootstrap, WindowsDnsRecoveryStartup},
    windows_helper_attachment::{
        current_process_stamp, installed_adapter_helper_path, launch_elevated_adapter_helper,
    },
};
use std::{
    future::Future,
    io,
    os::windows::{ffi::OsStrExt, io::AsHandle},
    sync::{Arc, Weak},
    time::{Duration, UNIX_EPOCH},
};
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{Instant, sleep, timeout_at},
};

pub use centeral_vpn::windows_adapter_elevated_bootstrap::WindowsDnsRecoveryOutcome;
pub(super) type RecoveryRoster = Roster<RecoveryRun>;

pub(super) struct RecoveryRun {
    task: Option<JoinHandle<io::Result<WindowsDnsRecoveryOutcome>>>,
    result: Option<Result<WindowsDnsRecoveryOutcome, io::ErrorKind>>,
    owner_unobserved: bool,
}

/// Waiter for one original, profile-bound recovery. Dropping the waiter leaves
/// the actual process and in-flight recovery owned by the ServiceRuntime.
pub struct WindowsLocalDnsRecovery {
    original: Original<RecoveryRun>,
    roster: Weak<RecoveryRoster>,
}

impl WindowsLocalDnsRecovery {
    /// Whether this exact original run is still retained by its runtime.
    pub fn is_retained(&self) -> io::Result<bool> {
        self.roster.upgrade().map_or(Ok(false), |roster| {
            roster.contains(&self.original).map_err(io::Error::other)
        })
    }

    pub async fn wait(&self, deadline: Instant) -> io::Result<WindowsDnsRecoveryOutcome> {
        let joined = join(&self.original, deadline).await?;
        if let Some(roster) = self.roster.upgrade() {
            roster.release(&self.original).map_err(io::Error::other)?;
        }
        joined.map_err(io::Error::from)
    }
}

async fn join(
    original: &Original<RecoveryRun>,
    deadline: Instant,
) -> io::Result<Result<WindowsDnsRecoveryOutcome, io::ErrorKind>> {
    let mut run = timeout_at(deadline, original.lock())
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?;
    if let Some(task) = run.task.as_mut() {
        let completed = timeout_at(deadline, task)
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?;
        run.task = None;
        match completed {
            Ok(result) => run.result = Some(result.map_err(|error| error.kind())),
            // Task failure has no observation of the exact original child.
            // Keep the roster fenced and remember the failure for retries.
            Err(_) => run.owner_unobserved = true,
        }
    }
    if run.owner_unobserved {
        return Err(io::Error::other(
            "original local DNS recovery worker failed",
        ));
    }
    run.result
        .clone()
        .ok_or_else(|| io::Error::other("original local DNS recovery result unavailable"))
}

pub(super) async fn before_provider_shutdown(roster: &RecoveryRoster) -> Result<(), String> {
    if let Some(original) = roster.original()? {
        let _ = join(&original, Instant::now() + Duration::from_secs(10))
            .await
            .map_err(|error| error.to_string())?;
        roster.release(&original)?;
    }
    Ok(())
}

fn shutdown_or_expired(retirement: &Weak<Retirement>, deadline: Instant) -> bool {
    Instant::now() >= deadline
        || !retirement
            .upgrade()
            .is_some_and(|owner| owner.status() == RetirementStatus::Active)
}

fn owner_withdrawn(stop: Option<&watch::Receiver<bool>>) -> bool {
    stop.is_some_and(|stop| *stop.borrow() || stop.has_changed().is_err())
}

async fn wait_owner_withdrawal(mut stop: Option<watch::Receiver<bool>>) {
    match stop.as_mut() {
        Some(stop) => {
            let _ = stop.wait_for(|withdrawn| *withdrawn).await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn account_or_runtime_withdrawn(
    runtime: &Retirement,
    service: &CenteralService,
    account: &str,
    stop: Option<watch::Receiver<bool>>,
) {
    let account_changed = async {
        loop {
            if service.state.lock().await.local_public_key != account {
                return;
            }
            sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::select! {biased;
        _=runtime.wait_retiring()=>{},
        _=wait_owner_withdrawal(stop)=>{},
        _=account_changed=>{},
    }
}

async fn deliver_while_current<T>(
    delivery: impl Future<Output = io::Result<T>>,
    withdrawn: impl Future<Output = ()>,
) -> io::Result<T> {
    tokio::select! {biased;
        _=withdrawn=>Err(io::ErrorKind::Interrupted.into()),
        result=delivery=>result,
    }
}

async fn run_original(
    service: CenteralService,
    retirement: Weak<Retirement>,
    account: String,
    app: String,
    provider: centeral_sdk::underlay::WindowsProcessStamp,
    deadline: Instant,
    stop: Option<watch::Receiver<bool>>,
) -> io::Result<WindowsDnsRecoveryOutcome> {
    if owner_withdrawn(stop.as_ref()) || shutdown_or_expired(&retirement, deadline) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    if provider != current_process_stamp()? {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    if service.state.lock().await.local_public_key != account {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let (volume_serial, file_id) = centeral_vpn::windows_nrpt_profile(&service.base_path)?;
    let path = service.base_path.as_os_str().encode_wide().collect();
    let helper = installed_adapter_helper_path()?;
    let bootstrap = PendingElevatedBootstrap::new()?;
    let argument = bootstrap.dns_recovery_argument();
    let check_owner = retirement.clone();
    let check_stop = stop.clone();
    // This task owns the blocking launch through late UAC completion even when
    // the public waiter or runtime retirement times out.
    let owner = retirement.upgrade().ok_or(io::ErrorKind::Interrupted)?;
    let launch = owner
        .with_active_admission(|| {
            if owner_withdrawn(stop.as_ref()) || Instant::now() >= deadline {
                return Err("original DNS recovery launch expired".into());
            }
            Ok(tokio::task::spawn_blocking(move || {
                launch_elevated_adapter_helper(&argument, || {
                    !owner_withdrawn(check_stop.as_ref())
                        && !shutdown_or_expired(&check_owner, deadline)
                })
            }))
        })
        .map_err(io::Error::other)?;
    drop(owner);
    let child = launch.await.map_err(io::Error::other)??;
    let outcome = if owner_withdrawn(stop.as_ref())
        || shutdown_or_expired(&retirement, deadline)
        || service.state.lock().await.local_public_key != account
    {
        Err(io::ErrorKind::Interrupted.into())
    } else {
        let startup = UNIX_EPOCH
            .elapsed()
            .map_err(io::Error::other)
            .and_then(|now| {
                let left = deadline.saturating_duration_since(Instant::now());
                let not_after_unix_seconds = now
                    .as_secs()
                    .checked_add(left.as_secs().min(119))
                    .ok_or(io::ErrorKind::InvalidInput)?;
                if not_after_unix_seconds <= now.as_secs() {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                Ok(WindowsDnsRecoveryStartup {
                    path,
                    volume_serial,
                    file_id,
                    account,
                    app,
                    not_after_unix_seconds,
                })
            });
        match startup {
            Ok(startup) => match retirement.upgrade() {
                Some(runtime) => {
                    let delivery = bootstrap.deliver_dns_recovery(
                        child.as_handle(),
                        &helper,
                        &startup,
                        deadline,
                        || {
                            if owner_withdrawn(stop.as_ref())
                                || shutdown_or_expired(&retirement, deadline)
                                || !service
                                    .state
                                    .try_lock()
                                    .is_ok_and(|state| state.local_public_key == startup.account)
                            {
                                return Err(io::ErrorKind::Interrupted.into());
                            }
                            Ok(())
                        },
                    );
                    // Withdrawal drops this original in-flight exchange and
                    // closes its authenticated pipe even if our process lives.
                    // The process handle remains owned below through exit.
                    deliver_while_current(
                        delivery,
                        account_or_runtime_withdrawn(
                            &runtime,
                            &service,
                            &startup.account,
                            stop.clone(),
                        ),
                    )
                    .await
                }
                None => Err(io::ErrorKind::Interrupted.into()),
            },
            Err(error) => Err(error),
        }
    };
    // A pipe timeout or a late launch does not establish that the original
    // helper has exited. Do not release its process handle on either path.
    let exited = loop {
        if let Ok(Some(status)) = child.try_wait() {
            break status;
        }
        sleep(Duration::from_millis(100)).await;
    };
    if exited.success() {
        outcome
    } else {
        outcome.and(Err(io::Error::other(
            "original local DNS recovery helper failed",
        )))
    }
}

impl ServiceRuntime {
    /// Run an explicit local DNS recovery against this runtime's original
    /// profile. No VPN session or SDK preparation is needed.
    pub fn start_windows_local_dns_recovery_from_user_action(
        &self,
        app_id: &str,
        deadline: Instant,
    ) -> io::Result<WindowsLocalDnsRecovery> {
        self.start_local_dns_recovery(app_id, deadline, None)
    }

    /// Start explicit recovery owned by an exact UI scope. A withdrawn or
    /// dropped scope closes the authenticated command without releasing its
    /// actual helper process before the original exit is observed.
    pub fn start_windows_local_dns_recovery_from_user_action_with_stop(
        &self,
        app_id: &str,
        deadline: Instant,
        stop: watch::Receiver<bool>,
    ) -> io::Result<WindowsLocalDnsRecovery> {
        self.start_local_dns_recovery(app_id, deadline, Some(stop))
    }

    fn start_local_dns_recovery(
        &self,
        app_id: &str,
        deadline: Instant,
        stop: Option<watch::Receiver<bool>>,
    ) -> io::Result<WindowsLocalDnsRecovery> {
        if owner_withdrawn(stop.as_ref()) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if !centeral_vpn::client::is_network_client_app(app_id) || Instant::now() >= deadline {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let deadline = deadline.min(Instant::now() + Duration::from_secs(120));
        let scheduler = tokio::runtime::Handle::try_current().map_err(io::Error::other)?;
        let service = self
            .tasks
            .managed_service
            .as_ref()
            .ok_or(io::ErrorKind::NotConnected)?
            .clone();
        let account = service
            .state
            .try_lock()
            .map_err(io::Error::other)?
            .local_public_key
            .clone();
        super::validate_public_key(&account).map_err(|_| io::ErrorKind::PermissionDenied)?;
        let provider = current_process_stamp()?;
        let roster = &self.tasks.windows_local_dns_recovery;
        let app = app_id.to_owned();
        let retirement = Arc::downgrade(&self.retirement);
        let original = self
            .retirement
            .with_active_admission(|| {
                if self.tasks.windows_adapter_launch.original()?.is_some() {
                    return Err("original VPN helper still retained".into());
                }
                Ok(roster.park_with(|| RecoveryRun {
                    task: Some(scheduler.spawn(run_original(
                        service, retirement, account, app, provider, deadline, stop,
                    ))),
                    result: None,
                    owner_unobserved: false,
                })?)
            })
            .map_err(io::Error::other)?;
        Ok(WindowsLocalDnsRecovery {
            original,
            roster: Arc::downgrade(roster),
        })
    }

    /// Rejoin an existing local recovery when its original waiter was dropped.
    /// This never starts or reauthorizes a helper.
    pub fn original_windows_local_dns_recovery(
        &self,
    ) -> io::Result<Option<WindowsLocalDnsRecovery>> {
        let roster = &self.tasks.windows_local_dns_recovery;
        Ok(roster
            .original()
            .map_err(io::Error::other)?
            .map(|original| WindowsLocalDnsRecovery {
                original,
                roster: Arc::downgrade(roster),
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn withdrawn_desktop_scope_closes_original_delivery_even_while_runtime_lives() {
        let (owner, stop) = watch::channel(false);
        struct Pipe<'a>(&'a std::cell::Cell<bool>);
        impl Drop for Pipe<'_> {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        let entered = std::cell::Cell::new(false);
        let closed = std::cell::Cell::new(false);
        let delivery = async {
            let _original = Pipe(&closed);
            entered.set(true);
            std::future::pending::<io::Result<()>>().await
        };
        let mut hold = Box::pin(deliver_while_current(
            delivery,
            wait_owner_withdrawal(Some(stop.clone())),
        ));
        std::future::poll_fn(|cx| {
            assert!(hold.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert!(entered.get());
        assert!(!closed.get());
        owner.send_replace(true);
        assert_eq!(hold.await.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert!(closed.get());
        assert!(owner_withdrawn(Some(&stop)));
        let (owner, stop) = watch::channel(false);
        drop(owner);
        assert!(owner_withdrawn(Some(&stop)));
    }

    #[tokio::test]
    async fn sticky_withdrawal_drops_the_original_in_flight_delivery() {
        use std::{
            cell::Cell,
            future::{pending, poll_fn},
            task::Poll,
        };
        struct Escrow<'a>(&'a Cell<bool>);
        impl Drop for Escrow<'_> {
            fn drop(&mut self) {
                self.0.set(true);
            }
        }
        let dropped = Cell::new(false);
        let escrow = Escrow(&dropped);
        let (revoke, revoked) = tokio::sync::oneshot::channel();
        let delivery = async move {
            let _exact_pipe = escrow;
            pending::<io::Result<()>>().await
        };
        let withdrawn = async {
            revoked.await.unwrap();
        };
        let mut wait = Box::pin(deliver_while_current(delivery, withdrawn));
        poll_fn(|cx| {
            assert!(wait.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        assert!(!dropped.get());
        revoke.send(()).unwrap();
        assert_eq!(wait.await.unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert!(dropped.get());
    }

    #[tokio::test]
    async fn local_recovery_waiter_timeout_retains_original_worker_and_receipt() {
        let roster = Arc::new(RecoveryRoster::default());
        let (finish, pending) = tokio::sync::oneshot::channel();
        let original = roster
            .park(RecoveryRun {
                task: Some(tokio::spawn(async move {
                    pending.await.map_err(io::Error::other)?;
                    Ok(WindowsDnsRecoveryOutcome::Reconciled)
                })),
                result: None,
                owner_unobserved: false,
            })
            .unwrap();
        let first = WindowsLocalDnsRecovery {
            original: original.clone(),
            roster: Arc::downgrade(&roster),
        };
        assert_eq!(
            first.wait(Instant::now()).await.unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        drop(first);
        let same = roster.original().unwrap().unwrap();
        assert!(Arc::ptr_eq(&original, &same));
        finish.send(()).unwrap();
        let second = WindowsLocalDnsRecovery {
            original: same,
            roster: Arc::downgrade(&roster),
        };
        assert!(matches!(
            second
                .wait(Instant::now() + Duration::from_secs(2))
                .await
                .unwrap(),
            WindowsDnsRecoveryOutcome::Reconciled
        ));
        assert!(roster.original().unwrap().is_none());
    }
}
