//! Owned Windows adapter launcher for an explicit action in the in-process GUI.
use super::{
    ServiceRuntime,
    windows_adapter_launch_roster::{Original, RetainedElevation, Roster, startup_allowed},
};
use centeral_sdk::{
    Client, Endpoint,
    underlay::{
        LeaseBinding, PrepareUnderlay, UnderlayPhase, UnderlayQuery, UnderlayStatus,
        WindowsActivationReview, WindowsBindUnderlayHelper, WindowsProcessStamp, wire::Hello,
    },
};
use centeral_vpn::{
    windows_adapter_elevated_bootstrap::PendingElevatedBootstrap,
    windows_adapter_startup::{WindowsAdapterStartup, unix_ms},
    windows_helper_attachment::{
        ElevatedAdapterProcess, ProcessIdentity, current_process_stamp,
        installed_adapter_helper_path, launch_elevated_adapter_helper,
        verify_installed_adapter_helper,
    },
};
use std::{
    io::{self, Write},
    os::windows::io::{AsHandle, BorrowedHandle},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{Instant, sleep_until, timeout_at},
};

pub(super) type LaunchRoster = Roster<LaunchResources>;
const RETIRE_WAIT: Duration = Duration::from_secs(15);

/// A GUI waiter for the original operation whose resources are owned by the runtime.
pub struct WindowsAdapterLaunch {
    resources: Original<LaunchResources>,
    roster: Weak<LaunchRoster>,
    stop: watch::Sender<bool>,
}

pub(super) struct LaunchResources {
    sdk: Arc<Client>,
    intent: Option<PrepareUnderlay>,
    query: Option<UnderlayQuery>,
    binding: Option<LeaseBinding>,
    child: Option<LaunchedProcess>,
    elevation: RetainedElevation<ElevatedAdapterProcess>,
    writer: Option<JoinHandle<io::Result<()>>>,
    handed_off: bool,
    provider_closed: bool,
    joined_by_stop: bool,
    exit: Option<ExitStatus>,
}

enum LaunchedProcess {
    Ordinary(Child),
    Elevated(ElevatedAdapterProcess),
}

impl AsHandle for LaunchedProcess {
    fn as_handle(&self) -> BorrowedHandle<'_> {
        match self {
            Self::Ordinary(child) => child.as_handle(),
            Self::Elevated(child) => child.as_handle(),
        }
    }
}

impl LaunchedProcess {
    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        match self {
            Self::Ordinary(child) => child.try_wait(),
            Self::Elevated(child) => child.try_wait(),
        }
    }
}

/// Locally reviewed plaintext bootstrap DNS on the pinned physical adapter.
/// Each question pairs its canonical hostname with an AAAA selector.
#[derive(Clone)]
pub struct WindowsActivationBootstrap {
    pub server: std::net::SocketAddr,
    pub questions: Vec<(String, bool)>,
}

#[derive(Clone)]
enum Setup {
    Ordinary,
    Elevated,
    ElevatedWithAddresses,
    Forwarding,
    Ipv4Activation {
        bootstrap: WindowsActivationBootstrap,
        sample: std::net::Ipv4Addr,
    },
    Ipv4DnsRecovery,
}

struct StopOnCancel<'a> {
    stop: &'a watch::Sender<bool>,
    delivered: bool,
}

impl Drop for StopOnCancel<'_> {
    fn drop(&mut self) {
        if !self.delivered {
            self.stop.send_replace(true);
        }
    }
}

impl ServiceRuntime {
    /// Register the exact GUI operation before SDK preparation or child launch.
    pub fn reserve_windows_adapter_launch(
        &self,
        app_id: &str,
        endpoint: Endpoint,
        intent: PrepareUnderlay,
    ) -> io::Result<WindowsAdapterLaunch> {
        if endpoint.port != self.port() || !(1..=120).contains(&intent.attach_timeout_secs) {
            return Err(failed("invalid Windows adapter launch"));
        }
        let sdk = Client::from_pinned_endpoint(app_id, endpoint)
            .map_err(|_| failed("original Windows Provider endpoint unavailable"))?;
        let roster = &self.tasks.windows_adapter_launch;
        let resources = self
            .retirement
            .with_active_admission(|| {
                if self.tasks.windows_local_dns_recovery.original()?.is_some() {
                    return Err("original Windows DNS recovery still retained".into());
                }
                roster
                    .park(LaunchResources {
                        sdk: Arc::new(sdk),
                        intent: Some(intent),
                        query: None,
                        binding: None,
                        child: None,
                        elevation: RetainedElevation::default(),
                        writer: None,
                        handed_off: false,
                        provider_closed: false,
                        joined_by_stop: false,
                        exit: None,
                    })
                    .map_err(str::to_owned)
            })
            .map_err(io::Error::other)?;
        Ok(WindowsAdapterLaunch {
            resources,
            roster: Arc::downgrade(roster),
            stop: watch::channel(false).0,
        })
    }
}

impl WindowsAdapterLaunch {
    /// Run the explicit setup action. The single consent prompt runs in the
    /// authenticated helper. Cancelling this wait preserves the original owner.
    pub async fn start(&self, runtime: &ServiceRuntime, deadline: Instant) -> io::Result<()> {
        self.start_setup(runtime, deadline, Setup::Ordinary).await
    }

    /// An explicit GUI choice asks Windows for UAC consent. The original
    /// authenticated helper separately asks for adapter provisioning consent.
    pub async fn start_elevated_from_user_action(
        &self,
        runtime: &ServiceRuntime,
        deadline: Instant,
    ) -> io::Result<()> {
        self.start_setup(runtime, deadline, Setup::Elevated).await
    }

    /// The explicit action requests adapter provisioning and a separate local
    /// decision on the actual negotiated tunnel addresses.
    pub async fn start_elevated_with_addresses_from_user_action(
        &self,
        runtime: &ServiceRuntime,
        deadline: Instant,
    ) -> io::Result<()> {
        self.start_setup(runtime, deadline, Setup::ElevatedWithAddresses)
            .await
    }

    /// Review full activation from an explicit local action. The original
    /// setup intent remains available and neither the SDK underlay nor UAC is entered.
    pub async fn review_activation_from_user_action(
        &self,
        runtime: &ServiceRuntime,
        deadline: Instant,
    ) -> io::Result<WindowsActivationReview> {
        let mut stopped = self.stop.subscribe();
        let launch = timeout_at(deadline, self.resources.lock())
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?;
        runtime
            .retirement
            .with_active_admission(|| {
                if runtime
                    .tasks
                    .windows_adapter_launch
                    .contains(&self.resources)?
                {
                    Ok(())
                } else {
                    Err("foreign Windows helper launch".into())
                }
            })
            .map_err(io::Error::other)?;
        if !startup_allowed(&stopped, deadline) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let intent = launch
            .intent
            .clone()
            .ok_or_else(|| failed("original Windows helper launch already started"))?;
        let sdk = launch.sdk.clone();
        let result = tokio::select! { biased;
            _ = runtime.retirement.wait_retiring() => return Err(io::ErrorKind::Interrupted.into()),
            _ = stopped.wait_for(|value| *value) => return Err(io::ErrorKind::Interrupted.into()),
            result = timeout_at(deadline, sdk.review_windows_activation(intent)) => result,
        };
        if !startup_allowed(&stopped, deadline) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        result
            .map_err(|_| io::ErrorKind::TimedOut)?
            .map_err(io::Error::other)
    }

    /// Launch the original activation helper after successful pinned preflight.
    /// Returns the original binding after handoff. Transport and route receipts
    /// remain distinct later observations.
    pub async fn start_ipv4_activation_from_user_action(
        &self,
        runtime: &ServiceRuntime,
        deadline: Instant,
        bootstrap: WindowsActivationBootstrap,
        sample: std::net::Ipv4Addr,
    ) -> io::Result<LeaseBinding> {
        self.start_setup(
            runtime,
            deadline,
            Setup::Ipv4Activation { bootstrap, sample },
        )
        .await?;
        self.activation_binding(deadline)
            .await?
            .ok_or_else(|| failed("original activation binding unavailable"))
    }

    /// Authorize a separate DNS-only recovery helper. The original prepared
    /// binding authenticates the pipe and confers no adapter or route permission.
    pub async fn recover_ipv4_dns_from_user_action(
        &self,
        runtime: &ServiceRuntime,
        deadline: Instant,
    ) -> io::Result<LeaseBinding> {
        self.start_setup(runtime, deadline, Setup::Ipv4DnsRecovery)
            .await?;
        self.activation_binding(deadline)
            .await?
            .ok_or_else(|| failed("original DNS recovery binding unavailable"))
    }

    pub async fn activation_binding(&self, deadline: Instant) -> io::Result<Option<LeaseBinding>> {
        let launch = timeout_at(deadline, self.resources.lock())
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?;
        Ok(launch.binding.clone())
    }

    /// Future route-backed client activation uses this separate explicit action.
    /// No current Windows setup caller selects the forwarding purpose.
    #[allow(dead_code, reason = "Windows route acquisition is unavailable")]
    pub(super) async fn start_forwarding_from_user_action(
        &self,
        runtime: &ServiceRuntime,
        deadline: Instant,
    ) -> io::Result<()> {
        self.start_setup(runtime, deadline, Setup::Forwarding).await
    }

    async fn start_setup(
        &self,
        runtime: &ServiceRuntime,
        deadline: Instant,
        setup: Setup,
    ) -> io::Result<()> {
        let mut stopped = self.stop.subscribe();
        let mut launch = timeout_at(deadline, self.resources.lock())
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?;
        if *stopped.borrow() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        runtime
            .retirement
            .with_active_admission(|| {
                if runtime
                    .tasks
                    .windows_adapter_launch
                    .contains(&self.resources)?
                {
                    Ok(())
                } else {
                    Err("foreign Windows helper launch".into())
                }
            })
            .map_err(io::Error::other)?;
        let intent = launch
            .intent
            .take()
            .ok_or_else(|| failed("original Windows helper launch already started"))?;
        let mut cancel = StopOnCancel {
            stop: &self.stop,
            delivered: false,
        };
        let worker_stopped = stopped.clone();
        let result = tokio::select! { biased;
            _ = runtime.retirement.wait_retiring() => Err(io::ErrorKind::Interrupted.into()),
            _ = stopped.wait_for(|value| *value) => Err(io::ErrorKind::Interrupted.into()),
            result = launch.start_original(runtime, intent, deadline, setup, worker_stopped) => result,
        };
        if result.is_err()
            && !launch.handed_off
            && matches!(&launch.child, Some(LaunchedProcess::Ordinary(_)))
        {
            launch.stop_original_child(deadline).await?;
        }
        // A late UAC completion belongs to the roster. Stop/retry waits for
        // the original process after this command drops its bootstrap endpoint.
        cancel.delivered = result.is_ok();
        result
    }

    pub async fn original_status(&self, deadline: Instant) -> io::Result<Option<UnderlayStatus>> {
        let launch = timeout_at(deadline, self.resources.lock())
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?;
        launch.original_status(deadline).await
    }

    /// Request exact Provider closure and rejoin the runtime's original child.
    pub async fn stop_and_join(&self, deadline: Instant) -> io::Result<Option<ExitStatus>> {
        self.stop.send_replace(true);
        let mut launch = timeout_at(deadline, self.resources.lock())
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?;
        let result = launch.stop_and_join(deadline).await?;
        if let Some(roster) = self.roster.upgrade() {
            roster.release(&self.resources).map_err(failed)?;
        }
        launch.joined_by_stop = true;
        Ok(result)
    }

    /// Evidence from the retained original launch after successful Stop and
    /// join. An absent SDK status is never evidence that Prepare was unsent.
    pub async fn verified_no_prepare_after_join(&self, deadline: Instant) -> io::Result<bool> {
        let launch = timeout_at(deadline, self.resources.lock())
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?;
        Ok(*self.stop.borrow()
            && launch.joined_by_stop
            && launch.query.is_none()
            && launch.binding.is_none()
            && !launch.handed_off
            && launch.child.is_none()
            && launch.writer.is_none()
            && !launch.elevation.pending())
    }
}

pub(super) async fn before_provider_shutdown(roster: &LaunchRoster) -> Result<(), String> {
    if let Some(original) = roster.original()? {
        let deadline = Instant::now() + RETIRE_WAIT;
        let mut launch = timeout_at(deadline, original.lock())
            .await
            .map_err(|_| "original Windows helper command still running")?;
        launch
            .settle_elevation_for_cleanup(deadline)
            .await
            .map_err(|e| e.to_string())?;
        if !launch.handed_off {
            launch
                .stop_original_child(deadline)
                .await
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

pub(super) async fn after_provider_shutdown(roster: &LaunchRoster) -> Result<(), String> {
    if let Some(original) = roster.original()? {
        let deadline = Instant::now() + RETIRE_WAIT;
        let mut launch = timeout_at(deadline, original.lock())
            .await
            .map_err(|_| "original Windows helper command still running")?;
        if launch.handed_off && !launch.provider_closed {
            let status = launch
                .original_status(deadline)
                .await
                .map_err(|e| e.to_string())?;
            if !status.is_some_and(|status| {
                status.phase == UnderlayPhase::Closed && !status.cleanup_pending
            }) {
                return Err("original Windows helper cleanup remains pending".into());
            }
            launch.provider_closed = true;
        }
        launch
            .join_original(deadline)
            .await
            .map_err(|e| e.to_string())?;
        roster.release(&original)?;
    }
    Ok(())
}

impl LaunchResources {
    async fn start_original(
        &mut self,
        runtime: &ServiceRuntime,
        intent: PrepareUnderlay,
        outer_deadline: Instant,
        setup: Setup,
        stopped: watch::Receiver<bool>,
    ) -> io::Result<()> {
        let sdk = self.sdk.clone();
        let provider = timeout_at(outer_deadline, sdk.windows_underlay_provider_identity())
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?
            .map_err(|_| failed("original Windows Provider identity unavailable"))?;
        if provider.provider_instance_id != intent.provider_instance_id
            || provider.provider_generation != intent.provider_generation
            || provider.account_id != intent.account_id
            || provider.process != current_process_stamp()?
        {
            return Err(failed("Windows Provider identity changed"));
        }
        if matches!(&setup, Setup::Ipv4Activation { .. }) {
            let review = timeout_at(
                outer_deadline,
                sdk.review_windows_activation(intent.clone()),
            )
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?
            .map_err(io::Error::other)?;
            if review != WindowsActivationReview::CanAttempt {
                return Err(io::ErrorKind::Unsupported.into());
            }
        }
        let path = installed_adapter_helper_path()?;
        let lease_expires_at_unix_seconds = intent.configuration.expires_at_unix_seconds;
        let attach_budget = Duration::from_secs(u64::from(intent.attach_timeout_secs));
        let now = Instant::now();
        let deadline = outer_deadline.min(now + attach_budget);
        if deadline <= now {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let attach_by_unix_ms = unix_ms()?
            .checked_add(deadline.duration_since(now).as_millis() as u64)
            .ok_or_else(|| failed("Windows attachment deadline overflow"))?;
        self.query = Some(UnderlayQuery {
            provider_instance_id: intent.provider_instance_id.clone(),
            provider_generation: intent.provider_generation,
            operation_id: intent.operation_id.clone(),
        });
        let prepared = timeout_at(deadline, sdk.prepare_windows_underlay(intent))
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?
            .map_err(|_| failed("original Windows underlay preparation failed"))?;
        self.binding = Some(prepared.binding.clone());
        if let Setup::Ipv4Activation { bootstrap, .. } = &setup {
            runtime
                .review_windows_bootstrap_dns(
                    &prepared.binding,
                    bootstrap.server,
                    &bootstrap.questions,
                )
                .and_then(|review| review.confirm())
                .map_err(io::Error::other)?;
        }
        if Instant::now() >= deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let bootstrap = match &setup {
            Setup::Ordinary => {
                runtime
                    .retirement
                    .with_active_admission(|| {
                        let child = Command::new(&path)
                            .stdin(Stdio::piped())
                            .stdout(Stdio::null())
                            .stderr(Stdio::inherit())
                            .spawn()
                            .map_err(|e| e.to_string())?;
                        self.child = Some(LaunchedProcess::Ordinary(child));
                        Ok(())
                    })
                    .map_err(io::Error::other)?;
                None
            }
            Setup::Elevated
            | Setup::ElevatedWithAddresses
            | Setup::Forwarding
            | Setup::Ipv4Activation { .. }
            | Setup::Ipv4DnsRecovery => {
                let pending = PendingElevatedBootstrap::new()?;
                let argument = pending.argument();
                let retirement = Arc::downgrade(&runtime.retirement);
                let stop_for_launch = stopped.clone();
                runtime.retirement.with_active_admission(|| {
                    // The runtime roster owns the worker before it can yield a
                    // late hProcess, even if the GUI waiter or admission ends.
                    self.elevation.park(move || {
                        launch_elevated_adapter_helper(&argument, || {
                            startup_allowed(&stop_for_launch, deadline)
                                && retirement.upgrade().is_some_and(|owner| {
                                    owner.status() == super::runtime_retirement::RetirementStatus::Active
                                })
                        })
                    }).map_err(|error| error.to_string())
                }).map_err(io::Error::other)?;
                self.finish_elevation(deadline).await?;
                Some(pending)
            }
        };
        let child = self
            .child
            .as_ref()
            .expect("child retained immediately after spawn");
        verify_installed_adapter_helper(child.as_handle())?;
        let observed = ProcessIdentity::observe(child.as_handle())?;
        let (pid, creation_filetime, sid) = observed.parts();
        let child_stamp = WindowsProcessStamp {
            pid,
            creation_filetime,
            user_sid: sid.to_vec(),
        };
        if child_stamp.user_sid != provider.process.user_sid {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let review = runtime
            .review_windows_adapter_process(&prepared.binding, child.as_handle())
            .map_err(|_| failed("original Windows helper review unavailable"))?;
        if review.binding() != &prepared.binding || review.child() != &child_stamp {
            return Err(failed("original Windows helper review changed"));
        }
        let decision = match setup {
            Setup::ElevatedWithAddresses => review.confirm_addresses(),
            Setup::Forwarding => review.confirm_forwarding(),
            Setup::Ipv4Activation { sample, .. } => review.confirm_ipv4_activation(sample),
            Setup::Ipv4DnsRecovery => review.confirm_ipv4_dns_recovery(),
            Setup::Ordinary | Setup::Elevated => review.confirm(),
        };
        decision.map_err(|_| failed("original Windows helper review revoked"))?;
        let bound = timeout_at(
            deadline,
            sdk.bind_windows_underlay_helper(WindowsBindUnderlayHelper {
                binding: prepared.binding.clone(),
                child: child_stamp,
            }),
        )
        .await
        .map_err(|_| io::ErrorKind::TimedOut)?
        .map_err(|_| failed("original Windows helper binding failed"))?;
        if bound.status.helper_bound || bound.status.phase != UnderlayPhase::WaitingForHelper {
            return Err(failed("original Windows helper binding retired"));
        }
        let startup = WindowsAdapterStartup {
            provider: provider.process,
            pipe: bound.pipe,
            hello: Hello {
                binding: prepared.binding,
                ticket: prepared.ticket,
            },
            attach_by_unix_ms,
            lease_expires_at_unix_seconds,
        };
        startup.deadlines()?;
        if let Some(bootstrap) = bootstrap {
            runtime
                .retirement
                .with_active_admission(|| {
                    if !startup_allowed(&stopped, deadline) {
                        return Err("original Windows helper attachment expired".into());
                    }
                    // A partial elevated bootstrap may have reached the original.
                    // Cleanup therefore depends on the original Provider receipt.
                    self.handed_off = true;
                    Ok(())
                })
                .map_err(io::Error::other)?;
            let child = self
                .child
                .as_ref()
                .ok_or_else(|| failed("original elevated helper unavailable"))?;
            return bootstrap
                .deliver(child.as_handle(), &path, &startup, deadline)
                .await;
        }
        let bytes = startup.encode()?;
        runtime
            .retirement
            .with_active_admission(|| {
                if !startup_allowed(&stopped, deadline) {
                    return Err("original Windows helper attachment expired".into());
                }
                let Some(LaunchedProcess::Ordinary(child)) = self.child.as_mut() else {
                    return Err("original Windows helper unavailable".into());
                };
                let mut stdin = child
                    .stdin
                    .take()
                    .ok_or("original Windows helper stdin unavailable")?;
                // Park the handoff before writing the first byte. Joining the writer
                // by reference keeps the exact task retained across waiter cancellation.
                self.handed_off = true;
                self.writer = Some(tokio::task::spawn_blocking(move || stdin.write_all(&bytes)));
                Ok(())
            })
            .map_err(io::Error::other)?;
        self.join_writer(deadline).await
    }

    /// Read the original Provider's observable state for the owning GUI.
    async fn original_status(&self, deadline: Instant) -> io::Result<Option<UnderlayStatus>> {
        let Some(query) = self.query.clone() else {
            return Ok(None);
        };
        let status = timeout_at(deadline, self.sdk.windows_underlay_status(query))
            .await
            .map_err(|_| io::ErrorKind::TimedOut)?
            .map_err(|_| failed("original Windows underlay status unavailable"))?;
        if let (Some(expected), Some(status)) = (&self.binding, &status) {
            if expected != &status.binding {
                return Err(failed("original Windows underlay binding changed"));
            }
        }
        Ok(status)
    }

    /// Ask the same SDK endpoint to stop, confirm its exact Closed status, then
    /// join the original child. Preserve this owner when cleanup is pending.
    async fn stop_and_join(&mut self, deadline: Instant) -> io::Result<Option<ExitStatus>> {
        let sdk = self.sdk.clone();
        self.settle_elevation_for_cleanup(deadline).await?;
        if !self.handed_off {
            self.stop_original_child(deadline).await?;
        }
        if self.query.is_some() {
            if let Some(binding) = self.binding.clone() {
                timeout_at(deadline, sdk.stop_windows_underlay(binding))
                    .await
                    .map_err(|_| io::ErrorKind::TimedOut)?
                    .map_err(|_| failed("original Windows underlay stop failed"))?;
            }
            loop {
                match self.original_status(deadline).await? {
                    Some(status)
                        if status.phase == UnderlayPhase::Closed && !status.cleanup_pending =>
                    {
                        self.provider_closed = true;
                        break;
                    }
                    Some(status) if self.binding.is_none() => {
                        self.binding = Some(status.binding.clone());
                        timeout_at(deadline, sdk.stop_windows_underlay(status.binding))
                            .await
                            .map_err(|_| io::ErrorKind::TimedOut)?
                            .map_err(|_| failed("original Windows underlay stop failed"))?;
                    }
                    _ => wait_tick(deadline).await?,
                }
            }
        }
        self.join_original(deadline).await?;
        Ok(self.exit)
    }

    async fn join_original(&mut self, deadline: Instant) -> io::Result<()> {
        while let Some(child) = self.child.as_mut() {
            if let Some(status) = child.try_wait()? {
                self.exit = Some(status);
                self.child = None;
                break;
            }
            if let Err(error) = wait_tick(deadline).await {
                if !self.provider_closed {
                    return Err(error);
                }
                self.stop_original_child(deadline).await?;
                break;
            }
        }
        self.join_writer(deadline).await
    }

    async fn join_writer(&mut self, deadline: Instant) -> io::Result<()> {
        if let Some(writer) = self.writer.as_mut() {
            let result = timeout_at(deadline, writer)
                .await
                .map_err(|_| io::ErrorKind::TimedOut)?;
            self.writer = None;
            result.map_err(|_| failed("Windows helper startup writer stopped"))??;
        }
        Ok(())
    }

    async fn finish_elevation(&mut self, deadline: Instant) -> io::Result<()> {
        if let Some(child) = self.elevation.finish(deadline).await? {
            self.child = Some(LaunchedProcess::Elevated(child));
        }
        Ok(())
    }

    async fn settle_elevation_for_cleanup(&mut self, deadline: Instant) -> io::Result<()> {
        match self.finish_elevation(deadline).await {
            // If the OS call finished without a process handle there was no
            // possibility of authenticating a child or delivering bootstrap.
            Err(_) if !self.elevation.pending() && !self.handed_off => Ok(()),
            result => result,
        }
    }

    async fn stop_original_child(&mut self, deadline: Instant) -> io::Result<()> {
        if self.handed_off && !self.provider_closed {
            return Err(failed("original Windows adapter cleanup still pending"));
        }
        let Some(child) = self.child.as_mut() else {
            return Ok(());
        };
        let exited = match child {
            LaunchedProcess::Ordinary(child) => {
                drop(child.stdin.take());
                match child.try_wait()? {
                    Some(status) => status,
                    None => {
                        if let Err(error) = child.kill() {
                            if child.try_wait()?.is_none() {
                                return Err(error);
                            }
                        }
                        child.wait()?
                    }
                }
            }
            // The shell handle can precede image verification and need not
            // confer PROCESS_TERMINATE. Closing the startup exchange leaves a
            // finite helper wait. Retain this handle until observed exit.
            LaunchedProcess::Elevated(child) => loop {
                if let Some(status) = child.try_wait()? {
                    break status;
                }
                wait_tick(deadline).await?;
            },
        };
        self.exit = Some(exited);
        self.child = None;
        Ok(())
    }
}

async fn wait_tick(deadline: Instant) -> io::Result<()> {
    let now = Instant::now();
    if now >= deadline {
        return Err(io::ErrorKind::TimedOut.into());
    }
    sleep_until((now + Duration::from_millis(100)).min(deadline)).await;
    Ok(())
}

fn failed(message: &'static str) -> io::Error {
    io::Error::other(message)
}
