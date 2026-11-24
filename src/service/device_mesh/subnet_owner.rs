//! Original-Provider subnet observation ownership. No route or packet admission.
use super::super::SlotState;
use super::subnet_advertisement::{self as advertisement, Publication};
use super::subnet_policy::Selection;
use super::{Binding, Result, Slot, owner, registration as endpoint_registration, store};
use crate::service::{CenteralService, ServiceState};
use centeral_sdk::protocol::{AppRecord, Target};
use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[path = "subnet_connection.rs"]
pub(in crate::service::device_mesh) mod connection;
#[path = "subnet_control.rs"]
mod control;
pub use connection::{DeviceSubnetSetupPhase, DeviceSubnetSetupSnapshot};
#[cfg(any(target_os = "linux", target_os = "android"))]
#[path = "subnet_session_worker.rs"]
mod session_worker;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub use connection::{
    DeviceSubnetConfirmationRecovery, DeviceSubnetConnectionCompletion,
    DeviceSubnetConnectionDescription, DeviceSubnetConnectionHandle, DeviceSubnetConnectionPhase,
    DeviceSubnetConnectionReview, DeviceSubnetConnectionSnapshot,
};
#[path = "subnet_packets.rs"]
pub(in crate::service::device_mesh) mod packets;
pub use control::{
    DeviceSubnetAdvertisement, DeviceSubnetGrant, DeviceSubnetPublication,
    DeviceSubnetPublicationReview, DeviceSubnetReview, DeviceSubnetSaved, DeviceSubnetSetupReview,
    DeviceSubnetStatus, DeviceSubnetTransit, DeviceSubnetWithdrawalError,
    DeviceSubnetWithdrawalReview, DeviceSubnetWithdrawalSaved,
};
pub use packets::{
    DeviceSubnetNativeCleanup, DeviceSubnetNativeLease, DeviceSubnetNativePlan,
    DeviceSubnetNativePrepared, DeviceSubnetNativeRole, DeviceSubnetNativeStatus,
    DeviceSubnetNativeWrite, DeviceSubnetPacket, DeviceSubnetPacketAddressReview,
    DeviceSubnetPacketAddresses, DeviceSubnetPacketLease, DeviceSubnetPacketReview,
    DeviceSubnetPacketStatus, DeviceSubnetWriteOutcome,
};

#[cfg(all(target_os = "linux", feature = "linux-vpn"))]
pub use packets::{
    DeviceSubnetConsumerHandle, DeviceSubnetConsumerPhase, DeviceSubnetConsumerSnapshot,
};

pub(in crate::service::device_mesh) fn registration() -> AppRecord {
    AppRecord {
        id: advertisement::APP.into(),
        display_name: advertisement::NAME.into(),
        protocols: vec![advertisement::PROTOCOL.into()],
    }
}
struct Observation {
    binding: Binding,
    publication: Publication,
    live: Arc<AtomicBool>,
    _watch: crate::net::ConnectionGenerationGuard,
}
struct Selected {
    binding: Binding,
    observation: Arc<AtomicBool>,
    selection: Selection,
}
#[derive(Default)]
pub(in crate::service::device_mesh) struct State {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    connections: BTreeMap<[u8; 32], Arc<session_worker::Worker>>,
    observations: BTreeMap<[u8; 32], Observation>,
    selected: BTreeMap<[u8; 32], Selected>,
    packets: BTreeMap<String, Arc<packets::Enrollment>>,
}
impl State {
    fn reclaim_packets(&mut self, state: &ServiceState) {
        self.packets.retain(|_, packet| !packet.reclaimable(state));
    }
    fn close_packet_admission(&self) {
        for packet in self.packets.values() {
            packet.close();
        }
    }
    fn clear_selected(&mut self) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        for connection in self.connections.values() {
            connection.request_stop();
        }
        self.close_packet_admission();
        self.selected.clear();
    }
    pub(in crate::service::device_mesh) fn clear(&mut self) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        for connection in self.connections.values() {
            connection.request_stop();
        }
        for packet in self.packets.values() {
            packet.close();
        }
        self.selected.clear();
        self.observations.clear();
    }
    fn clear_peer(&mut self, peer: [u8; 32]) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        if let Some(connection) = self.connections.get(&peer) {
            connection.request_stop();
        }
        for packet in self
            .packets
            .values()
            .filter(|packet| packet.remote() == peer)
        {
            packet.close();
        }
        self.selected.remove(&peer);
        self.observations.remove(&peer);
    }
    pub(in crate::service::device_mesh) fn state_changed(&mut self, state: &ServiceState) {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        for connection in self.connections.values() {
            connection.state_changed(state);
        }
        for packet in self.packets.values() {
            packet.state_changed(state);
        }
        self.reclaim_packets(state);
        if state.apps.iter().find(|app| app.id == advertisement::APP) != Some(&registration()) {
            self.clear();
            return;
        }
        let account = crate::service::decode_public_key(&state.local_public_key).ok();
        let local = crate::service::decode_public_key(&state.current_device_id).ok();
        let removed: Vec<_> = self
            .observations
            .iter()
            .filter_map(|(peer, observation)| {
                (account != Some(observation.binding.account)
                    || local != Some(observation.binding.local)
                    || owner::require_device(state, observation.binding.local).is_err()
                    || owner::require_device(state, *peer).is_err())
                .then_some(*peer)
            })
            .collect();
        for peer in removed {
            self.clear_peer(peer);
        }
        self.prune(crate::service::unix_millis());
    }
    fn prune(&mut self, now_ms: u64) {
        let expired: Vec<_> = self
            .observations
            .iter()
            .filter_map(|(peer, observation)| {
                (!observation.live.load(Ordering::Acquire)
                    || observation.publication.eligible_at(now_ms).is_err())
                .then_some(*peer)
            })
            .collect();
        // This runs under the original Slot mutex. An old callback only flips
        // its own marker and cannot remove a newer generation's map entry.
        for peer in expired {
            self.clear_peer(peer);
        }
    }
    fn observation(
        &self,
        binding: &Binding,
        checkpoint: &store::SubnetCheckpoint,
        now_ms: u64,
    ) -> Result<&Observation> {
        let observation = self
            .observations
            .get(&binding.remote)
            .ok_or("No current authenticated subnet publication")?;
        let original = &observation.binding;
        if original.account != binding.account
            || original.local != binding.local
            || original.remote != binding.remote
            || original.provider != binding.provider
            || original.epoch != binding.epoch
            || original.generation != binding.generation
            || !observation.live.load(Ordering::Acquire)
            || observation.publication.eligible_at(now_ms).is_err()
            || checkpoint
                .observations()
                .find(|(peer, _)| **peer == binding.remote)
                .map(|(_, publication)| publication)
                != Some(&observation.publication)
        {
            return Err("Original subnet publication changed or expired".into());
        }
        Ok(observation)
    }
}

/// The same Binding representation as the existing endpoint controller. All
/// reads occur while its original state/Slot/control ownership is held.
fn binding_locked(
    service: &CenteralService,
    state: &ServiceState,
    slot: &SlotState,
    remote: [u8; 32],
) -> Result<Binding> {
    if slot.stopped || slot.debt.is_some() {
        return Err("Original mesh owner is closed or requires recovery".into());
    }
    let account = crate::service::decode_public_key(&state.local_public_key)?;
    let local = crate::service::decode_public_key(&state.current_device_id)?;
    owner::require_device(state, local)?;
    owner::require_device(state, remote)?;
    if local == remote {
        return Err("Choose another linked device".into());
    }
    let app = state.apps.iter().find(|app| app.id == super::APP).cloned();
    if app
        .as_ref()
        .is_some_and(|app| app != &endpoint_registration())
    {
        return Err("Saved endpoint registration differs; no registration was replaced".into());
    }
    let mut owned: Vec<_> = slot.coordinators.keys().copied().collect();
    let book = if let Some(owner) = &slot.owner {
        let (book, journal) = owner.subnet_binding_snapshot(service, state)?;
        if let Some(journal) = journal {
            owned.extend(journal.records().map(|intent| intent.device));
        }
        Some(book)
    } else {
        None
    };
    owned.sort_unstable();
    owned.dedup();
    let generation = service.network.as_ref().and_then(|network| {
        network
            .connection_observations()
            .into_iter()
            .find(|row| row.peer == remote)
            .map(|row| row.generation)
    });
    Ok(Binding {
        account,
        local,
        remote,
        provider: service.persistent_forward_instance.clone(),
        epoch: slot.caller_epoch,
        book,
        app,
        generation,
        owned,
    })
}
fn current_registration(state: &ServiceState) -> Result<()> {
    if state.apps.iter().find(|app| app.id == advertisement::APP) != Some(&registration()) {
        return Err("Subnet policies require their exact explicit registration".into());
    }
    Ok(())
}
fn proved_account(service: &CenteralService, peer: [u8; 32], account: [u8; 32]) -> bool {
    service.peer_accounts.read().is_ok_and(|proofs| {
        proofs
            .get(&peer)
            .and_then(|value| crate::service::decode_public_key(value).ok())
            == Some(account)
    })
}
fn protected_endpoints(service: &CenteralService) -> Result<Vec<centeral_sdk::subnet::Ipv4Prefix>> {
    let network = service
        .network
        .as_ref()
        .ok_or("No current transport observation")?;
    let mut prefixes = Vec::new();
    for address in network.native_underlay_destinations()? {
        if let std::net::IpAddr::V4(address) = address {
            prefixes.push(
                centeral_sdk::subnet::Ipv4Prefix::new(address, 32)
                    .map_err(|_| "Invalid transport endpoint")?,
            );
        }
    }
    prefixes.sort_unstable();
    prefixes.dedup();
    Ok(prefixes) // Transport hosts only, not complete OS route/interface evidence.
}

impl Slot {
    /// Only this recognized builtin protocol is consumed. This method cannot
    /// instantiate an owner, registration or profile on incoming data.
    pub(in crate::service) async fn receive_subnet_message(
        &self,
        service: &CenteralService,
        peer: [u8; 32],
        app: &str,
        target: &Target,
        protocol: &str,
        bytes: &[u8],
    ) -> bool {
        if app != advertisement::APP || protocol != advertisement::PROTOCOL {
            return false;
        }
        let _ = self
            .accept_subnet_message(service, peer, target, bytes)
            .await;
        true
    }
    async fn accept_subnet_message(
        &self,
        service: &CenteralService,
        peer: [u8; 32],
        target: &Target,
        bytes: &[u8],
    ) -> Result<()> {
        let generation = service
            .tcp_v2_current_event_generation(peer)
            .ok_or("Subnet message has no current authenticated event generation")?;
        let publication = Publication::decode(bytes)
            .map_err(|error| format!("Invalid subnet publication: {error:?}"))?;
        let _control = self.caller_control.lock().await;
        let state = service.state.lock().await;
        let mut slot = self.inner.lock().map_err(|_| "Mesh slot poisoned")?;
        let binding = binding_locked(service, &state, &slot, peer)?;
        current_registration(&state)?;
        if !proved_account(service, peer, binding.account)
            || binding.generation != Some(generation)
            || service.tcp_v2_current_event_generation(peer) != Some(generation)
            || *target != Target::device(hex::encode(binding.local))
        {
            return Err("Subnet message identity, target or original generation differs".into());
        }
        let owner = slot.owner.clone().ok_or("No explicit subnet owner")?;
        let checkpoint = owner
            .subnet_checkpoint_locked(service, &state)?
            .ok_or("Subnet policies are not opted in on this Provider")?;
        let previous = checkpoint
            .observations()
            .find(|(key, _)| **key == peer)
            .map(|(_, value)| value);
        let next = checkpoint.with_observation(peer, publication.clone())?;
        let now_ms = crate::service::unix_millis();
        let eligible = publication.eligible_at(now_ms).is_ok();
        let identical_live = previous == Some(&publication)
            && eligible
            && slot
                .subnets
                .observation(&binding, &checkpoint, now_ms)
                .is_ok();
        if identical_live {
            return Ok(());
        }
        // Clear first: a newer expired/withdrawn claim cannot leave an older
        // longer-lived selection in place if persistence subsequently fails.
        slot.subnets.clear_peer(peer);
        let live = Arc::new(AtomicBool::new(true));
        let watch = if eligible {
            let closed = live.clone();
            Some(
                service
                    .network
                    .as_ref()
                    .ok_or("Network unavailable")?
                    .watch_connection_generation(peer, generation, move || {
                        closed.store(false, Ordering::Release);
                    })?,
            )
        } else {
            None
        };
        if let Err(error) = owner.save_subnet_locked(service, &state, Some(&checkpoint), &next) {
            slot.subnets.clear();
            return Err(error);
        }
        if let Some(watch) = watch {
            if !live.load(Ordering::Acquire)
                || service.tcp_v2_current_event_generation(peer) != Some(generation)
                || publication
                    .eligible_at(crate::service::unix_millis())
                    .is_err()
            {
                return Err(
                    "Subnet high-water saved; original observation is no longer live".into(),
                );
            }
            slot.subnets.observations.insert(
                peer,
                Observation {
                    binding,
                    publication,
                    live,
                    _watch: watch,
                },
            );
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "subnet_paired_tests.rs"]
mod paired_tests;
#[cfg(test)]
#[path = "subnet_owner_tests.rs"]
mod tests;
