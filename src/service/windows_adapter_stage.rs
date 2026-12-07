//! Original Provider side of the opt-in adapter-only transaction. A prepared
//! adapter establishes no IP configuration, packet transport or DNS coverage.
use super::{
    windows_adapter_first_write::{FirstCommandWriter, while_live},
    windows_underlay_ledger::setup_retirement::SetupRetirementGate,
};
use centeral_sdk::{
    underlay::{LeaseBinding, WindowsProcessStamp},
    vpn::ClientConfiguration,
};
use centeral_vpn::windows_adapter_protocol::windows_forward_wire::IO_WAIT;
use centeral_vpn::windows_adapter_protocol::{
    AdapterCleanup, AdapterFailureBoundary, AdapterMessage as Frame, AdapterReceipt,
    AddressSetupStatus, read_adapter_message, recover_provider_cleanup,
    validate_address_configuration, write_adapter_message,
};
use centeral_vpn::windows_helper_attachment::ConnectedHelper;
use std::{future::Future, io, net::Ipv4Addr, sync::Mutex, sync::atomic::Ordering, time::Duration};
#[path = "windows_forward_worker.rs"]
mod forwarding;
use tokio::{sync::watch, time::Instant};

#[derive(Default)]
pub(super) struct AdapterStage(
    Mutex<State>,
    Mutex<AddressSetupStatus>,
    forwarding::Owner,
    std::sync::atomic::AtomicBool,
    ipv4::Activation,
    Mutex<Option<Ipv4Purpose>>,
    Mutex<Option<Ipv4ActivationProfile>>,
    Mutex<Option<Ipv4DnsRecoveryOutcome>>,
);
#[derive(Default)]
enum State {
    #[default]
    Idle,
    Approved(WindowsProcessStamp, Purpose),
    Pending(Option<AdapterReceipt>),
    BeforeNativeCommit,
    SetupRetired,
}
#[path = "windows_provider_addresses.rs"]
mod addresses;
pub(super) use addresses::Purpose;
#[path = "windows_provider_ipv4_activation.rs"]
mod ipv4;
use centeral_vpn::windows_adapter_protocol::{
    Ipv4ActivationProfile, Ipv4ActivationUnavailableReason, Ipv4DnsRecoveryOutcome,
};
pub use ipv4::WindowsIpv4ActivationStatus;
#[derive(Clone)]
struct Ipv4Purpose {
    sample: Ipv4Addr,
    profile: Ipv4ActivationProfile,
}

enum Outcome {
    Prepared(AdapterReceipt),
    Terminal {
        adapter: Option<AdapterReceipt>,
        pending: bool,
    },
}
impl AdapterStage {
    pub(super) fn approve(&self, child: WindowsProcessStamp, purpose: Purpose) -> io::Result<()> {
        let mut s = self
            .0
            .lock()
            .map_err(|_| io::Error::other("adapter owner unavailable"))?;
        if !matches!(*s, State::Idle) {
            return Err(invalid());
        }
        *s = State::Approved(child, purpose);
        self.3.store(
            purpose == Purpose::WithForwarding,
            std::sync::atomic::Ordering::Release,
        );
        if purpose != Purpose::AdapterOnly {
            self.record_address_result(AddressSetupStatus::AwaitingLocalDecision);
        }
        Ok(())
    }
    pub(super) fn approve_ipv4(
        &self,
        child: WindowsProcessStamp,
        sample: Ipv4Addr,
        profile: Ipv4ActivationProfile,
    ) -> io::Result<()> {
        let mut mode = self.5.lock().map_err(|_| invalid())?;
        if mode.is_some() {
            return Err(invalid());
        }
        self.approve(child, Purpose::WithForwarding)?;
        *mode = Some(Ipv4Purpose { sample, profile });
        Ok(())
    }
    pub(super) fn approve_dns_recovery(
        &self,
        child: WindowsProcessStamp,
        profile: Ipv4ActivationProfile,
    ) -> io::Result<()> {
        let mut request = self.6.lock().map_err(|_| invalid())?;
        if request.is_some() {
            return Err(invalid());
        }
        self.approve(child, Purpose::AdapterOnly)?;
        *request = Some(profile);
        Ok(())
    }
    pub(super) fn dns_recovery_status(&self) -> io::Result<Option<Ipv4DnsRecoveryOutcome>> {
        if self.6.lock().map_err(|_| invalid())?.is_none() {
            return Err(invalid());
        }
        Ok(*self.7.lock().map_err(|_| invalid())?)
    }
    pub(super) fn is_ipv4_activation(&self) -> bool {
        self.5.lock().is_ok_and(|mode| mode.is_some())
    }
    pub(super) fn activation_status(&self) -> watch::Receiver<WindowsIpv4ActivationStatus> {
        self.4.status.subscribe()
    }
    pub(super) fn suspend_packets(&self) {
        self.4.packets_stopped.send_replace(true);
    }
    pub(super) fn request_activation_close(&self) {
        self.suspend_packets();
        self.4.explicit_close.send_replace(true);
    }
    pub(super) fn activation_closed(&self) -> bool {
        self.4.terminal_confirmed.load(Ordering::Acquire)
    }
    fn enter(&self, child: &WindowsProcessStamp) -> io::Result<Option<Purpose>> {
        let mut s = self.0.lock().map_err(|_| invalid())?;
        match &*s {
            State::Idle => Ok(None),
            State::Approved(expected, purpose) if expected == child => {
                let purpose = *purpose;
                *s = State::Pending(None);
                Ok(Some(purpose))
            }
            _ => Err(invalid()),
        }
    }
    fn accept(&self, binding: &LeaseBinding, response: Frame) -> io::Result<Outcome> {
        let mut s = self.0.lock().map_err(|_| invalid())?;
        match (&*s, response) {
            (
                State::Pending(None),
                Frame::Prepared {
                    binding: b,
                    adapter,
                },
            ) if &b == binding => {
                *s = State::Pending(Some(adapter));
                Ok(Outcome::Prepared(adapter))
            }
            (
                State::Pending(None),
                Frame::Failed {
                    binding: b,
                    boundary,
                    cleanup,
                },
            ) if &b == binding => {
                if cleanup == AdapterCleanup::Closed
                    && boundary == AdapterFailureBoundary::InitializationUncertain
                {
                    return Err(invalid());
                }
                Ok(Outcome::Terminal {
                    adapter: None,
                    pending: cleanup == AdapterCleanup::Pending,
                })
            }
            (
                State::Pending(expected),
                Frame::Closed {
                    binding: b,
                    adapter,
                },
            ) if &b == binding && expected == &adapter => Ok(Outcome::Terminal {
                adapter,
                pending: false,
            }),
            (
                State::Pending(expected),
                Frame::CleanupPending {
                    binding: b,
                    adapter,
                },
            ) if &b == binding && expected == &adapter => Ok(Outcome::Terminal {
                adapter,
                pending: true,
            }),
            _ => Err(invalid()),
        }
    }
    fn record_address_result(&self, status: AddressSetupStatus) {
        if let Ok(mut result) = self.1.lock() {
            *result = status;
        }
    }
    pub(super) fn address_result(&self) -> io::Result<AddressSetupStatus> {
        self.1.lock().map(|result| *result).map_err(|_| invalid())
    }
    pub(super) fn finish_address_observation(&self) {
        if let Ok(mut result) = self.1.lock() {
            if matches!(
                *result,
                AddressSetupStatus::AwaitingLocalDecision
                    | AddressSetupStatus::AwaitingAddressObservation
            ) {
                *result = AddressSetupStatus::Interrupted;
            }
        }
    }
    pub(super) fn setup_retirement(&self) -> SetupRetirementGate {
        if self.4.commit_entered.load(Ordering::Acquire) || self.2.attempted() {
            return SetupRetirementGate::Unconfirmed;
        }
        let Ok(state) = self.0.lock() else {
            return SetupRetirementGate::Unconfirmed;
        };
        match &*state {
            State::Idle | State::Approved(_, _) | State::BeforeNativeCommit => {
                SetupRetirementGate::BeforeNativeCommit
            }
            State::SetupRetired => SetupRetirementGate::VerifiedSetupOnly,
            State::Pending(_) => SetupRetirementGate::Unconfirmed,
        }
    }
    pub(super) async fn drive(
        &self,
        mut helper: ConnectedHelper,
        binding: &LeaseBinding,
        child: &WindowsProcessStamp,
        mut stopped: watch::Receiver<bool>,
        deadline: Instant,
        configuration: &ClientConfiguration,
        original_current: impl Fn() -> io::Result<()> + Sync,
        address_current: impl Fn() -> io::Result<()> + Sync,
        prepare_original: impl Future<Output = io::Result<()>>,
        report_pending: impl Fn() + Send + Sync,
    ) -> io::Result<()> {
        helper.revalidate()?;
        let (channel, check) = helper.control_parts()?;
        let (mut rd, mut wr) = tokio::io::split(channel);
        if *stopped.borrow() || stopped.has_changed().is_err() || Instant::now() >= deadline {
            return Err(invalid());
        }
        check()?;
        let Some(purpose) = self.enter(child)? else {
            return Ok(());
        };
        let recovery = self.6.lock().map_err(|_| invalid())?.clone();
        if let Some(profile) = recovery {
            // This mode never sends CommitProvisioning or CommitIpv4Activation.
            *self.0.lock().map_err(|_| invalid())? = State::BeforeNativeCommit;
            let current = || {
                check()?;
                original_current()
            };
            let mut guarded = FirstCommandWriter {
                stream: &mut wr,
                stop: stopped.clone(),
                deadline,
                attempted: false,
                before_poll: &current,
                on_submit: &|| {},
            };
            let frame = Frame::PrepareIpv4DnsRecovery {
                binding: binding.clone(),
                profile,
            };
            while_live(
                deadline,
                stopped.clone(),
                write_adapter_message(&mut guarded, &frame),
            )
            .await?;
            drop(guarded);
            // Preserve this original read while the explicit recovery dialog and
            // exact journal reconciliation run; no adapter is admitted by it.
            let response = read_adapter_message(&mut rd).await?;
            let Frame::Ipv4DnsRecoveryReported {
                binding: b,
                outcome,
            } = response
            else {
                return Err(invalid());
            };
            if b != *binding {
                return Err(invalid());
            }
            ipv4::send_control(
                &mut wr,
                &Frame::TerminalAck {
                    binding: binding.clone(),
                    adapter: None,
                },
                &check,
            )
            .await?;
            *self.7.lock().map_err(|_| invalid())? = Some(outcome);
            return Ok(());
        }
        let lease_seconds = configuration.expires_at_unix_seconds;
        let activation = self.5.lock().map_err(|_| invalid())?.clone();
        let prepare = match &activation {
            Some(mode) => Frame::PrepareIpv4Activation {
                binding: binding.clone(),
                configuration: configuration.clone(),
                sample: mode.sample,
                profile: mode.profile.clone(),
            },
            None => addresses::prepare_for(purpose, binding, configuration),
        };
        if purpose != Purpose::AdapterOnly {
            if let Err(error) = addresses::unix_seconds().and_then(|now| {
                validate_address_configuration(binding, configuration, lease_seconds, now)?;
                address_current()
            }) {
                *self.0.lock().map_err(|_| invalid())? = State::BeforeNativeCommit;
                self.record_address_result(AddressSetupStatus::Failed);
                return Err(error);
            }
        }
        // Debt is recorded before the first byte; a partial write or lost receipt
        // cannot be converted into evidence that creation never ran.
        let current = || {
            check()?;
            original_current()
        };
        let mut guarded = FirstCommandWriter {
            stream: &mut wr,
            stop: stopped.clone(),
            deadline,
            attempted: false,
            before_poll: &current,
            on_submit: &|| {},
        };
        let sent = while_live(
            deadline,
            stopped.clone(),
            write_adapter_message(&mut guarded, &prepare),
        )
        .await;
        let attempted = guarded.attempted;
        drop(guarded);
        if let Err(e) = sent {
            if !attempted {
                *self.0.lock().map_err(|_| invalid())? = State::BeforeNativeCommit;
            }
            return Err(e);
        }
        if activation.is_some() {
            match while_live(deadline, stopped.clone(), read_adapter_message(&mut rd)).await? {
                Frame::Ipv4ActivationCanAttempt { binding: b } if &b == binding => check()?,
                Frame::Ipv4ActivationUnavailable { binding: b, reason } if &b == binding => {
                    check()?;
                    ipv4::send_control(
                        &mut wr,
                        &Frame::TerminalAck {
                            binding: binding.clone(),
                            adapter: None,
                        },
                        &check,
                    )
                    .await?;
                    let status = match reason {
                        Ipv4ActivationUnavailableReason::DnsPolicyUnavailable => {
                            WindowsIpv4ActivationStatus::Unavailable
                        }
                        Ipv4ActivationUnavailableReason::DnsRecoveryRequired => {
                            WindowsIpv4ActivationStatus::CleanupNeeded
                        }
                        Ipv4ActivationUnavailableReason::DnsJournalInaccessible => {
                            WindowsIpv4ActivationStatus::DnsJournalInaccessible
                        }
                    };
                    self.4.status.send_replace(status);
                    *self.0.lock().map_err(|_| invalid())? = State::BeforeNativeCommit;
                    return Ok(());
                }
                _ => return Err(invalid()),
            }
        }
        let committed = std::sync::atomic::AtomicBool::new(false);
        let result = super::windows_adapter_commit::after_local_decision(
            &mut rd,
            &mut wr,
            binding,
            &stopped,
            deadline,
            &check,
            &original_current,
            &committed,
        )
        .await;
        let reply = match result {
            Ok(reply) => reply,
            Err(error) => {
                // Prepare was completely sent; the only native authorization is Commit.
                // An incomplete first Prepare write above remains its own transport debt.
                if !committed.load(std::sync::atomic::Ordering::Acquire) {
                    *self.0.lock().map_err(|_| invalid())? = State::BeforeNativeCommit;
                }
                return Err(error);
            }
        };
        let prepared = self.accept(binding, reply)?;
        let adapter = match prepared {
            Outcome::Prepared(adapter) => adapter,
            Outcome::Terminal { adapter, pending } => {
                self.2.drain().await?;
                return self
                    .finish_terminal(
                        &mut rd,
                        &mut wr,
                        binding,
                        adapter,
                        pending,
                        &check,
                        report_pending,
                    )
                    .await;
            }
        };
        if let Some(mode) = activation {
            let deadline = ipv4::expiry(configuration)?;
            let authorize = || {
                original_current()?;
                address_current()?;
                Ok(())
            };
            let terminal = ipv4::start(
                &mut rd,
                &mut wr,
                binding,
                adapter,
                &stopped,
                deadline,
                &self.4,
                &check,
                &authorize,
                prepare_original,
            )
            .await?;
            if let Some(terminal) = terminal {
                let Outcome::Terminal { adapter, pending } = self.accept(binding, terminal)? else {
                    return Err(invalid());
                };
                self.2.drain().await?;
                return self
                    .finish_terminal(
                        &mut rd,
                        &mut wr,
                        binding,
                        adapter,
                        pending,
                        &check,
                        report_pending,
                    )
                    .await;
            }
            return self
                .run_ipv4(
                    &mut rd,
                    &mut wr,
                    binding,
                    adapter,
                    configuration,
                    mode.sample,
                    &stopped,
                    deadline,
                    &check,
                    &original_current,
                    &report_pending,
                )
                .await;
        }
        if purpose != Purpose::AdapterOnly {
            let authorize = || {
                original_current()?;
                validate_address_configuration(
                    binding,
                    configuration,
                    lease_seconds,
                    addresses::unix_seconds()?,
                )?;
                address_current()
            };
            if let Some(reply) = addresses::negotiate(
                &mut rd,
                &mut wr,
                binding,
                adapter,
                &mut stopped,
                lease_seconds,
                &check,
                authorize,
                |status| self.record_address_result(status),
            )
            .await?
            {
                let Outcome::Terminal { adapter, pending } = self.accept(binding, reply)? else {
                    return Err(invalid());
                };
                self.2.drain().await?;
                return self
                    .finish_terminal(
                        &mut rd,
                        &mut wr,
                        binding,
                        adapter,
                        pending,
                        &check,
                        report_pending,
                    )
                    .await;
            }
        }
        let reply = self
            .wait_adapter_terminal(
                &mut rd,
                &mut wr,
                binding,
                adapter,
                &mut stopped,
                configuration,
                &check,
                &original_current,
                &report_pending,
            )
            .await;
        self.2.drain().await?;
        let reply = reply?;
        check()?;
        let Outcome::Terminal {
            adapter: receipt,
            pending,
        } = self.accept(binding, reply)?
        else {
            return Err(invalid());
        };
        self.finish_terminal(
            &mut rd,
            &mut wr,
            binding,
            receipt,
            pending,
            &check,
            report_pending,
        )
        .await
    }

    async fn run_ipv4(
        &self,
        rd: &mut (impl tokio::io::AsyncRead + Unpin),
        wr: &mut (impl tokio::io::AsyncWrite + Unpin),
        binding: &LeaseBinding,
        adapter: AdapterReceipt,
        configuration: &ClientConfiguration,
        sample: Ipv4Addr,
        stopped: &watch::Receiver<bool>,
        deadline: Instant,
        check: &(impl Fn() -> io::Result<()> + Sync),
        original_current: &(impl Fn() -> io::Result<()> + Sync),
        report_pending: &impl Fn(),
    ) -> io::Result<()> {
        use WindowsIpv4ActivationStatus as Status;
        let mut close = self.4.explicit_close.subscribe();
        let mut loss = stopped.clone();
        let mut packet_stop = self.4.packets_stopped.subscribe();
        let mut closing = false;
        let mut suspending = false;
        let mut pending = false;
        let mut effective = false;
        let current = || {
            if *stopped.borrow()
                || *self.4.packets_stopped.borrow()
                || *self.4.explicit_close.borrow()
                || Instant::now() >= deadline
            {
                return Err(io::ErrorKind::Interrupted.into());
            }
            check()?;
            original_current()
        };
        loop {
            let (message, transfer) = {
                let reading = read_adapter_message(rd);
                tokio::pin!(reading);
                loop {
                    tokio::select! {biased;
                        message=&mut reading=>break (message?,None),
                        _=async {
                            // Drop the watch read guard before draining or sending the close frame.
                            let _ = close.wait_for(|value| *value).await;
                        },if !closing&&!pending=>{
                            self.2.drain().await?;
                            closing=true;
                            self.4.status.send_replace(Status::Closing);
                            ipv4::send_control(wr,&Frame::Close{binding:binding.clone(),adapter:Some(adapter)},check).await?;
                        }
                        _=async{tokio::select!{_=loss.wait_for(|value|*value)=>{},_=packet_stop.wait_for(|value|*value)=>{},_=tokio::time::sleep_until(deadline)=>{}}},if !suspending&&!closing&&!pending=>{
                            self.2.drain().await?;
                            suspending=true;
                            self.4.status.send_replace(Status::SuspensionPending);
                            ipv4::send_control(wr,&Frame::SuspendIpv4Activation{binding:binding.clone(),adapter},check).await?;
                        }
                        offer=self.2.take(),if effective&&!closing&&!suspending&&!pending&&!self.2.attempted()=>{
                            let Some(offer)=offer? else {continue};
                            let Some(transfer)=self.2.admit(offer,binding,configuration,&current).await? else {continue};
                            match self.2.start(&transfer,wr,binding,adapter,&current,packet_stop.clone(),deadline).await {
                                Ok(true)=>{
                                    let response=tokio::time::timeout(IO_WAIT,reading).await.map_err(|_|io::ErrorKind::TimedOut);
                                    match response {
                                        Ok(Ok(message))=>break (message,Some(transfer)),
                                        Ok(Err(error))=>{forwarding::Owner::settle(transfer,true,false).await;return Err(error);}
                                        Err(error)=>{forwarding::Owner::settle(transfer,true,false).await;return Err(error.into());}
                                    }
                                }
                                Ok(false)=>{forwarding::Owner::settle(transfer,false,true).await;self.2.reset_unstarted()?;}
                                Err(error)=>{forwarding::Owner::settle(transfer,true,false).await;return Err(error);}
                            }
                        }
                    }
                }
            };
            if let Some(mut transfer) = transfer {
                if matches!(&message, Frame::ForwardingStarted{binding:b,adapter:a} if b==binding&&*a==adapter)
                {
                    let result = transfer
                        .run(rd, wr, &current, packet_stop.clone(), deadline)
                        .await;
                    let joined = transfer.helper_stopped();
                    forwarding::Owner::settle(transfer, result.is_err(), joined).await;
                    if !joined {
                        result?;
                        return Err(invalid());
                    }
                    continue;
                }
                let declined = matches!(&message, Frame::ForwardingDeclined{binding:b,adapter:a} if b==binding&&*a==adapter);
                forwarding::Owner::settle(transfer, true, declined).await;
                if declined {
                    continue;
                }
            }
            check()?;
            match message {
                Frame::Ipv4ActivationReported { .. } if !effective && !pending => {
                    let observed = ipv4::observe(message, binding, adapter, configuration, sample)?;
                    if observed == Status::Failed {
                        self.4.status.send_replace(Status::Failed);
                    } else if !closing && !suspending && current().is_ok() {
                        effective = true;
                        self.4.status.send_replace(observed);
                    }
                }
                Frame::Ipv4ActivationSuspended {
                    binding: b,
                    adapter: a,
                } if &b == binding && a == adapter && suspending => {
                    if !closing {
                        self.4.status.send_replace(Status::SuspendedRetained);
                    }
                }
                Frame::Ipv4ActivationSuspensionIncomplete {
                    binding: b,
                    adapter: a,
                } if &b == binding && a == adapter && suspending => {
                    if !closing {
                        self.4.status.send_replace(Status::SuspensionIncomplete);
                    }
                }
                Frame::CleanupPending {
                    binding: b,
                    adapter: Some(a),
                } if &b == binding && a == adapter && !pending => {
                    self.2.drain().await?;
                    pending = true;
                    report_pending();
                    ipv4::send_control(
                        wr,
                        &Frame::TerminalAck {
                            binding: binding.clone(),
                            adapter: Some(adapter),
                        },
                        check,
                    )
                    .await?;
                }
                Frame::Ipv4ActivationClosed {
                    binding: b,
                    adapter: a,
                } if &b == binding && a == adapter => {
                    self.2.drain().await?;
                    ipv4::send_control(
                        wr,
                        &Frame::TerminalAck {
                            binding: binding.clone(),
                            adapter: Some(adapter),
                        },
                        check,
                    )
                    .await?;
                    self.4.terminal_confirmed.store(true, Ordering::Release);
                    self.4.status.send_replace(Status::Closed);
                    return Ok(());
                }
                _ => return Err(invalid()),
            }
        }
    }

    /// Route acquisition owns this registration. No existing setup path calls it.
    #[allow(dead_code, reason = "Windows native route acquisition is unavailable")]
    pub(super) fn packet_forwarder_for_verified_routes(
        &self,
        activation: &centeral_vpn::client::WindowsForwardingActivation,
        binding: &LeaseBinding,
        configuration: &ClientConfiguration,
    ) -> io::Result<tokio::sync::mpsc::Sender<centeral_vpn::client::WindowsPacketHandoff>> {
        if !self.is_ipv4_activation()
            || *self.4.packets_stopped.borrow()
            || !matches!(
                *self.4.status.borrow(),
                WindowsIpv4ActivationStatus::EffectiveIpv4 { .. }
            )
        {
            return Err(invalid());
        }
        if !matches!(
            *self.0.lock().map_err(|_| invalid())?,
            State::Pending(Some(_))
        ) {
            return Err(invalid());
        }
        self.2.register(activation, binding, configuration)
    }

    async fn wait_adapter_terminal(
        &self,
        rd: &mut (impl tokio::io::AsyncRead + Unpin),
        wr: &mut (impl tokio::io::AsyncWrite + Unpin),
        binding: &LeaseBinding,
        adapter: AdapterReceipt,
        stop: &mut watch::Receiver<bool>,
        configuration: &ClientConfiguration,
        check: &(impl Fn() -> io::Result<()> + Sync),
        original_current: &(impl Fn() -> io::Result<()> + Sync),
        report_pending: &impl Fn(),
    ) -> io::Result<Frame> {
        let remaining = std::time::UNIX_EPOCH.elapsed().ok().map_or(0, |now| {
            configuration
                .expires_at_unix_seconds
                .saturating_sub(now.as_secs())
        });
        if remaining > 3600 {
            return Err(invalid());
        }
        let expires = Instant::now() + Duration::from_secs(remaining);
        let stop_read = stop.clone();
        let current = || {
            if *stop_read.borrow() || stop_read.has_changed().is_err() || Instant::now() >= expires
            {
                return Err(io::ErrorKind::Interrupted.into());
            }
            check()?;
            original_current()
        };
        let may_forward = self.3.load(std::sync::atomic::Ordering::Acquire)
            && self.address_result()? == AddressSetupStatus::AddressesPreferred;
        loop {
            let (mut transfer, reply) = {
                // Keep the exact control read alive through a possible mode
                // switch. It can already contain a crossing terminal frame.
                let terminal = read_adapter_message(rd);
                tokio::pin!(terminal);
                loop {
                    tokio::select! {biased;
                        message=&mut terminal=>return message,
                        _=async {tokio::select!{_=stop.wait_for(|stop|*stop)=>{},_=tokio::time::sleep_until(expires)=>{}}}=>{
                            check()?;
                            tokio::time::timeout(Duration::from_secs(10),write_adapter_message(wr,&Frame::Close{binding:binding.clone(),adapter:Some(adapter)}))
                                .await.map_err(|_|io::ErrorKind::TimedOut)??;
                            // Bound the initial wait, then publish retained debt
                            // without losing this exact already-entered read.
                            tokio::select! {biased;
                                response=&mut terminal=>return response,
                                _=tokio::time::sleep(Duration::from_secs(10))=>report_pending(),
                            }
                            return terminal.await;
                        }
                        handoff=self.2.take(), if may_forward && !self.2.attempted()=>{
                            let Some(offered)=handoff? else { return Err(invalid()) };
                            let Some(transfer)=self.2.admit(offered,binding,configuration,&current).await? else { continue };
                            match self.2.start(&transfer,wr,binding,adapter,&current,stop_read.clone(),expires).await {
                                Ok(true)=>{
                                    let response=tokio::time::timeout(IO_WAIT,terminal).await
                                        .map_err(|_|io::Error::from(io::ErrorKind::TimedOut)).and_then(|result|result);
                                    break (transfer,response);
                                }
                                Ok(false)=>{forwarding::Owner::settle(transfer,false,true).await;self.2.reset_unstarted()?;}
                                Err(error)=>{forwarding::Owner::settle(transfer,true,false).await;return Err(error);}
                            }
                        }
                    }
                }
            };
            match reply {
                Ok(Frame::ForwardingStarted {
                    binding: b,
                    adapter: a,
                }) if &b == binding && a == adapter => {}
                Ok(Frame::ForwardingDeclined {
                    binding: b,
                    adapter: a,
                }) if &b == binding && a == adapter => {
                    forwarding::Owner::settle(transfer, true, true).await;
                    continue;
                }
                Ok(frame @ (Frame::Closed { .. } | Frame::CleanupPending { .. })) => {
                    forwarding::Owner::settle(transfer, true, false).await;
                    return Ok(frame);
                }
                other => {
                    forwarding::Owner::settle(transfer, true, false).await;
                    return Err(other.err().unwrap_or_else(invalid));
                }
            }
            let ran = transfer
                .run(rd, wr, &current, stop_read.clone(), expires)
                .await;
            let joined = transfer.helper_stopped();
            forwarding::Owner::settle(transfer, ran.is_err(), joined).await;
            if !joined {
                ran?;
            }
            // Exact binary Stop ACK made the stream aligned again. The parent
            // route owner may now restore its routes; this is not that proof.
        }
    }

    async fn finish_terminal(
        &self,
        rd: &mut (impl tokio::io::AsyncRead + Unpin),
        wr: &mut (impl tokio::io::AsyncWrite + Unpin),
        binding: &LeaseBinding,
        adapter: Option<AdapterReceipt>,
        pending: bool,
        check: impl Fn() -> io::Result<()>,
        report_pending: impl Fn() + Send + Sync,
    ) -> io::Result<()> {
        check()?;
        let ack = Frame::TerminalAck {
            binding: binding.clone(),
            adapter,
        };
        tokio::time::timeout(Duration::from_secs(10), write_adapter_message(wr, &ack))
            .await
            .map_err(|_| io::ErrorKind::TimedOut)??;
        if pending {
            report_pending();
            recover_provider_cleanup(rd, wr, binding, adapter, check).await?;
        }
        *self.0.lock().map_err(|_| invalid())? = State::SetupRetired;
        Ok(())
    }
}
fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "original Windows adapter stage unfinished",
    )
}
