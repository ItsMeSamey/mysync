//! Distinct local consent and mutation boundary for negotiated tunnel addresses.
use super::{WindowsAdapterStage, invalid, window_open, within_operation};
use crate::windows_adapter_protocol::windows_forward_wire::{NativeRead, PacketDevice};
use crate::windows_adapter_protocol::{
    AdapterCleanup, AdapterMessage as Frame, AdapterReceipt, AddressDecisionOutcome, AddressPoll,
    AddressPrompt, AddressSetupOutcome, classify_address_prompt,
    drive_prepared_helper_with_packets, read_adapter_message, validate_address_configuration,
    write_adapter_message,
};
use centeral_sdk::{underlay::LeaseBinding, vpn::ClientConfiguration};
use centeral_vpn_windows_adapter::{
    AdapterOwner, AddressConsent, PacketReceive, PacketSend, PacketSession, PacketStop,
};
use std::cell::RefCell;
use std::{io, time::UNIX_EPOCH};
use tokio::time::{Instant, sleep_until, timeout_at};

pub(super) fn validate_live_configuration(
    binding: &LeaseBinding,
    configuration: &ClientConfiguration,
    expiry: u64,
) -> io::Result<()> {
    let now = UNIX_EPOCH.elapsed().map_err(io::Error::other)?.as_secs();
    validate_address_configuration(binding, configuration, expiry, now)
}

pub(super) enum Next {
    WaitAdapterClose,
    CloseNow,
    Completed(AdapterCleanup),
}

pub(super) async fn prepare(
    stage: &mut WindowsAdapterStage,
    adapter: AdapterReceipt,
    configuration: &ClientConfiguration,
    expiry: u64,
    forwarding_requested: bool,
    cleanup_deadline: Instant,
) -> io::Result<Next> {
    if validate_live_configuration(&stage.binding, configuration, expiry).is_err() {
        return Ok(Next::CloseNow);
    }
    let Some(mut owner) = AdapterOwner::resume(&stage.binding) else {
        return Err(invalid());
    };
    let Some(original) = owner.published_identity() else {
        return Err(invalid());
    };
    if original.interface_luid() != adapter.interface_luid
        || original.interface_guid() != adapter.interface_guid
    {
        return Err(invalid());
    }
    let current = |stage: &WindowsAdapterStage| -> io::Result<()> {
        stage.check_current()?;
        validate_live_configuration(&stage.binding, configuration, expiry)
    };
    let approval = AddressConsent::ask_interactively(
        &stage.binding,
        original,
        configuration,
        stage.deadline.into_std(),
        || current(stage).is_ok(),
    );
    let (consent, choice) = match classify_address_prompt(approval, current(stage).is_ok()) {
        AddressPrompt::Approved(consent) => (Some(consent), AddressDecisionOutcome::Approved),
        AddressPrompt::Declined => (None, AddressDecisionOutcome::Declined),
        AddressPrompt::Failed => (None, AddressDecisionOutcome::Failed),
        AddressPrompt::FinishCleanup => return Ok(Next::CloseNow),
    };
    let forwarding_consent = if forwarding_requested && consent.is_some() {
        match AddressConsent::ask_packet_forwarding(
            &stage.binding,
            original,
            configuration,
            stage.deadline.into_std(),
            || current(stage).is_ok(),
        ) {
            Ok(approved) if current(stage).is_ok() => approved,
            _ => return Ok(Next::CloseNow),
        }
    } else {
        false
    };
    let decision = Frame::AddressDecision {
        binding: stage.binding.clone(),
        adapter,
        decision: choice,
    };
    within_operation(stage.deadline, stage.stopped.clone(), async {
        write_adapter_message(&mut stage.provider.channel(), &decision).await
    })
    .await?;
    let Some(consent) = consent else {
        return Ok(if choice == AddressDecisionOutcome::Failed {
            Next::CloseNow
        } else {
            Next::WaitAdapterClose
        });
    };
    let command = timeout_at(
        cleanup_deadline,
        read_adapter_message(&mut stage.provider.channel()),
    )
    .await
    .map_err(|_| io::ErrorKind::TimedOut)??;
    match command {
        Frame::Close {
            binding,
            adapter: Some(echo),
        } if binding == stage.binding && echo == adapter => return Ok(Next::CloseNow),
        Frame::CommitAddresses {
            binding,
            adapter: echo,
        } if binding == stage.binding && echo == adapter => {}
        _ => return Err(invalid()),
    }
    if current(stage).is_err() {
        return Ok(Next::CloseNow);
    }
    let binding = &stage.binding;
    let deadline = stage.deadline;
    let stopped = stage.stopped.clone();
    let mut stop_wait = stopped.clone();
    let (pipe, check_peer) = stage.provider.control_parts()?;
    let (mut read, mut write) = tokio::io::split(pipe);
    let current = || {
        window_open(deadline, &stopped).is_ok()
            && check_peer().is_ok()
            && validate_live_configuration(binding, configuration, expiry).is_ok()
    };
    let packets = RefCell::new(None);
    let mut device = OriginalDevice {
        binding,
        packet: &packets,
        current: &current,
        forwarding_consent,
    };
    let poll = || {
        if !current() {
            return AddressPoll::Stop;
        }
        if packets.borrow().is_none() {
            // Register the exact original rings to bring the Wintun link up for
            // DAD. This setup path performs no send, receive or forwarding.
            match owner.start_packet_session(
                original,
                configuration.clone(),
                deadline.into_std(),
                &current,
            ) {
                Ok(session) => *packets.borrow_mut() = Some(session),
                Err(_) if !current() => return AddressPoll::Stop,
                Err(_) => return AddressPoll::Report(AddressSetupOutcome::Failed),
            }
        }
        match owner.prepare_addresses(binding, configuration, &consent, &current) {
            Ok(observed) if observed.is_preferred() => {
                AddressPoll::Report(AddressSetupOutcome::AddressesPreferred)
            }
            Ok(_) => AddressPoll::Pending,
            Err(_) if !current() => AddressPoll::Stop,
            Err(_) => AddressPoll::Report(AddressSetupOutcome::Failed),
        }
    };
    let stop = async {
        tokio::select! {
            _ = stop_wait.wait_for(|value| *value) => {},
            _ = sleep_until(deadline) => {},
        }
    };
    drive_prepared_helper_with_packets(
        &mut read,
        &mut write,
        binding,
        adapter,
        stop,
        cleanup_deadline,
        &check_peer,
        || super::retry_adapter_cleanup(binding, Some(adapter)),
        Some(poll),
        Some((configuration, &mut device, &|| {
            AdapterOwner::mark_forwarding_entered(binding, original)
        })),
    )
    .await
    .map(Next::Completed)
}

pub(super) struct OriginalDevice<'a, F> {
    pub(super) binding: &'a LeaseBinding,
    pub(super) packet: &'a RefCell<Option<PacketSession>>,
    pub(super) current: &'a F,
    pub(super) forwarding_consent: bool,
}
impl<F: Fn() -> bool> PacketDevice for OriginalDevice<'_, F> {
    fn has_forwarding_consent(&self) -> bool {
        self.forwarding_consent
    }
    fn active(&self) -> bool {
        (self.current)() && self.packet.borrow().is_some()
    }
    fn receive(&mut self, buffer: &mut [u8]) -> io::Result<NativeRead> {
        let packet = self.packet.borrow();
        let packet = packet.as_ref().ok_or_else(invalid)?;
        match packet
            .try_receive(buffer, self.current)
            .map_err(|_| invalid())?
        {
            PacketReceive::Packet(n) => Ok(NativeRead::Packet(n)),
            PacketReceive::Empty => Ok(NativeRead::Empty),
            PacketReceive::Discarded => Ok(NativeRead::Discarded),
        }
    }
    fn send(&mut self, bytes: &[u8]) -> io::Result<bool> {
        let packet = self.packet.borrow();
        let packet = packet.as_ref().ok_or_else(invalid)?;
        Ok(packet
            .try_send(bytes, self.current)
            .map_err(|_| invalid())?
            == PacketSend::Sent)
    }
    fn stop(&mut self) -> io::Result<()> {
        if AdapterOwner::stop_packets_for_original(self.binding) != PacketStop::Closed {
            return Err(invalid());
        }
        self.packet.borrow_mut().take();
        Ok(())
    }
}
