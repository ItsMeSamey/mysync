//! One platform TUN writer for a bounded, fixed set of negotiated own devices.
//! The platform owns the descriptor/thread; this owner retains actual packet permits.
use super::{CenteralService, Slot, coordinator, owner};
use centeral_sdk::device_names::{NameAnswer, NameTarget, Question, alias_label};
use std::{
    collections::BTreeMap,
    net::Ipv4Addr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::Mutex as AsyncMutex;
type Result<T> = std::result::Result<T, String>;
const MAX_PEERS: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct DeviceMeshPacketPlan {
    pub local_address: Ipv4Addr,
    pub peer_addresses: Vec<(String, Ipv4Addr)>,
    pub mtu: u16,
}
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DeviceMeshTunWrite {
    pub id: u64,
    pub bytes: Vec<u8>,
}
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DeviceMeshPacketStatus {
    pub stopping: bool,
    pub writer_joined: bool,
    pub pending_write: bool,
    pub written: u64,
    pub not_written: u64,
    pub unknown_delivery: u64,
}
struct Member {
    coordinator: Arc<coordinator::Coordinator>,
    binding: owner::NativeBinding,
}
struct Write {
    id: u64,
    peer: [u8; 32],
    packet: owner::Packet,
}
#[derive(Default)]
struct Ledger {
    sequence: u64,
    next_peer: Option<[u8; 32]>,
    pending: Option<Write>,
    last: Option<(u64, bool)>,
    writer_joined: bool,
    written: u64,
    not_written: u64,
    unknown: u64,
}
impl Ledger {
    fn settle(&mut self, id: u64, written: bool) -> Result<()> {
        if self.last == Some((id, written)) {
            return Ok(());
        }
        if self.writer_joined || self.pending.as_ref().is_none_or(|entry| entry.id != id) {
            return Err("Original mesh TUN write is not pending".into());
        }
        // Called only after the original platform write completed, or was never
        // attempted. Timeout/queue admission is neither of these outcomes.
        self.pending.take();
        if written {
            self.written += 1;
        } else {
            self.not_written += 1;
        }
        self.last = Some((id, written));
        Ok(())
    }
    fn joined(&mut self) {
        if self.pending.take().is_some() {
            self.unknown += 1;
        }
        self.writer_joined = true;
    }
}
pub(super) struct PlatformPackets {
    plan: DeviceMeshPacketPlan,
    members: BTreeMap<[u8; 32], Member>,
    stopping: AtomicBool,
    io: AsyncMutex<()>,
    ledger: Mutex<Ledger>,
}
/// Sole platform writer capability, never reconstructed from JSON or a journal.
/// Dropping it closes admission, but cannot assert descriptor or thread closure.
pub struct DeviceMeshPacketLease {
    controller: super::caller::DeviceMeshController,
    owner: Arc<PlatformPackets>,
}
impl Drop for DeviceMeshPacketLease {
    fn drop(&mut self) {
        self.owner.request_stop();
    }
}
impl std::fmt::Debug for DeviceMeshPacketLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeviceMeshPacketLease(original platform writer)")
    }
}
impl DeviceMeshPacketLease {
    pub fn plan(&self) -> &DeviceMeshPacketPlan {
        &self.owner.plan
    }
    pub fn request_stop(&self) {
        self.owner.request_stop();
    }
    /// A fresh control-plane observation, not a retained kernel route pin or
    /// proof that a platform installed anything. Busy is explicitly unconfirmed.
    pub async fn validate_current(&self) -> Result<bool> {
        let _io = self.owner.io.lock().await;
        self.owner.open()?;
        let service = self.controller.service(false)?;
        for member in self.owner.members.values() {
            if !self.owner.validate(service, member).await? {
                return Ok(false);
            }
        }
        self.owner.open()?;
        Ok(true)
    }

    /// Answer one bounded device-name question using this original Endpoint lease.
    /// This performs no DNS installation, recursion, route change or packet grant.
    /// Busy or changed session authority yields SERVFAIL, never a saved address;
    /// an unavailable original Provider fails before the query is admitted.
    /// Invalid messages fail; names outside this account's zone receive REFUSED.
    /// This is a fresh observation, not continuing authority. A platform adapter
    /// must still fence delivery against its original slot's concurrent Stop.
    pub async fn answer_name(&self, query: &[u8]) -> Result<Vec<u8>> {
        let _io = self.owner.io.lock().await;
        // Retirement may begin while this query is queued behind packet IO.
        // Check the original runtime only after acquiring that owner's barrier.
        let response = self
            .owner
            .answer_name_locked(self.controller.service(false)?, query)
            .await?;
        self.controller.service(false)?;
        Ok(response)
    }

    /// Choose once, then validate the exact local resolver address against the
    /// original account's complete table, including revoked addresses. The
    /// platform retains the choice; this never reserves or relocates a route.
    pub async fn name_address(&self, expected: Option<Ipv4Addr>) -> Result<Ipv4Addr> {
        let _io = self.owner.io.lock().await;
        self.owner.open()?;
        let service = self.controller.service(false)?;
        let member = self
            .owner
            .members
            .first_key_value()
            .ok_or("Original mesh endpoint has no enrolled member")?
            .1;
        let address = member
            .coordinator
            .native_name_address(service, &member.binding, expected)
            .await?
            .ok_or("Original DNS address authority is busy")?;
        self.controller.service(false)?;
        self.owner.open()?;
        Ok(address)
    }

    pub fn status(&self) -> Result<DeviceMeshPacketStatus> {
        let ledger = self
            .owner
            .ledger
            .lock()
            .map_err(|_| "mesh writer ledger poisoned")?;
        Ok(DeviceMeshPacketStatus {
            stopping: self.owner.stopping.load(Ordering::Acquire),
            writer_joined: ledger.writer_joined,
            pending_write: ledger.pending.is_some(),
            written: ledger.written,
            not_written: ledger.not_written,
            unknown_delivery: ledger.unknown,
        })
    }
    /// Returns local bounded queue admission only, never a peer-delivery receipt.
    /// The coordinator retains accepted work through real sender settlement.
    pub async fn send(&self, bytes: Vec<u8>) -> Result<bool> {
        let _io = self.owner.io.lock().await;
        self.owner.open()?;
        if bytes.len() < 20 || bytes.len() > usize::from(self.owner.plan.mtu) || bytes[0] >> 4 != 4
        {
            return Err("Invalid mesh IPv4 packet length or family".into());
        }
        let destination = Ipv4Addr::new(bytes[16], bytes[17], bytes[18], bytes[19]);
        let member = self
            .owner
            .members
            .values()
            .find(|member| peer_address(&member.binding) == destination)
            .ok_or("Packet does not target an enrolled mesh host route")?;
        let service = self.controller.service(false)?;
        if !self.owner.validate(service, member).await? {
            return Ok(false);
        }
        self.owner.open()?;
        member.coordinator.native_send(service, bytes).await
    }
    /// One outstanding TUN write globally bounds copies and preserves replay of
    /// a lost poll response. The platform must retry settlement before polling
    /// again after a write; it must never write the same ID twice.
    pub async fn poll(&self) -> Result<Option<DeviceMeshTunWrite>> {
        self.owner.poll(self.controller.service(false)?).await
    }
    pub fn settle_write(&self, id: u64, written: bool) -> Result<()> {
        self.owner
            .ledger
            .lock()
            .map_err(|_| "mesh writer ledger poisoned")?
            .settle(id, written)
    }
    /// Only the retained platform owner calls this AFTER its original writer
    /// thread joined and its descriptor is closed. It is not a timeout escape.
    /// Missing write receipts become unknown delivery, never successful writes.
    pub async fn writer_joined(&self) -> Result<DeviceMeshPacketStatus> {
        self.owner.join_writer().await?;
        self.status()
    }
}
impl PlatformPackets {
    async fn answer_name_locked(&self, service: &CenteralService, query: &[u8]) -> Result<Vec<u8>> {
        // Caller holds io: join_writer cannot complete while an admitted query
        // awaits authority. No query owns a TUN handle.
        let first_member = self
            .members
            .first_key_value()
            .ok_or("Original mesh endpoint has no enrolled member")?
            .1;
        let first = &first_member.binding;
        let question =
            Question::parse(query, &first.account).ok_or("Invalid bounded mesh name question")?;
        if self.open().is_err() {
            return Ok(question.response(NameAnswer::Unavailable));
        }
        let target = question.target();
        let device = match &target {
            Some(NameTarget::Device(device)) => Some(*device),
            Some(NameTarget::Alias(label)) => match alias_device(service, first, label) {
                Ok(device) => device,
                Err(answer) => return Ok(question.response(answer)),
            },
            None => None,
        };
        // Validate the member supplying this address last, with no later await
        // before publication. The first enrolled member supplies local identity
        // and account authority for local, absent and foreign-zone questions.
        let member = device
            .and_then(|device| self.members.get(&device))
            .unwrap_or(first_member);
        if !matches!(self.validate(service, member).await, Ok(true)) {
            return Ok(question.response(NameAnswer::Unavailable));
        }
        let answer = match device {
            Some(device) if device == first.local_device => {
                NameAnswer::Address(local_address(first))
            }
            Some(device) => self
                .members
                .get(&device)
                .map(|member| NameAnswer::Address(peer_address(&member.binding)))
                .unwrap_or(NameAnswer::NotFound),
            None => NameAnswer::NotFound,
        };
        // Display-name changes do not increment mesh policy revision. Recheck
        // the same identity after the final authority await, without waiting or
        // silently switching to a different matching device.
        let answer = if let Some(NameTarget::Alias(label)) = &target {
            checked_alias_answer(service, first, label, device, answer)
        } else {
            answer
        };
        // Stop can close admission without taking io while validation awaits.
        // Discard positive results if Stop was observed during validation.
        Ok(question.response(if self.open().is_ok() {
            answer
        } else {
            NameAnswer::Unavailable
        }))
    }

    async fn join_writer(&self) -> Result<()> {
        self.request_stop();
        let _io = self.io.lock().await;
        self.ledger
            .lock()
            .map_err(|_| "mesh writer ledger poisoned")?
            .joined();
        Ok(())
    }

    pub(super) async fn poll(
        &self,
        service: &CenteralService,
    ) -> Result<Option<DeviceMeshTunWrite>> {
        let _io = self.io.lock().await;
        self.open()?;
        if let Some((peer, write)) = self.pending()? {
            let member = self
                .members
                .get(&peer)
                .ok_or("Original write peer missing")?;
            match self.validate(service, member).await {
                Ok(true) => {
                    self.open()?;
                    return Ok(Some(write));
                }
                outcome => {
                    self.request_stop();
                    return Err(outcome
                        .err()
                        .unwrap_or_else(|| "Original write binding cannot be confirmed".into()));
                }
            }
        }
        let next = self
            .ledger
            .lock()
            .map_err(|_| "mesh writer ledger poisoned")?
            .next_peer;
        let keys = self.members.keys().copied().collect::<Vec<_>>();
        let start = poll_start(&keys, next);
        for key in keys.iter().cycle().skip(start).take(keys.len()) {
            let member = &self.members[key];
            if !self.validate(service, member).await? {
                continue;
            }
            self.open()?;
            if let Some(packet) = member.coordinator.native_receive(service).await? {
                let mut ledger = self
                    .ledger
                    .lock()
                    .map_err(|_| "mesh writer ledger poisoned")?;
                self.open()?;
                let id = ledger
                    .sequence
                    .checked_add(1)
                    .filter(|id| *id <= i64::MAX as u64)
                    .ok_or("Mesh TUN write sequence exhausted")?;
                let result = DeviceMeshTunWrite {
                    id,
                    bytes: packet.bytes().to_vec(),
                };
                ledger.sequence = id;
                ledger.next_peer = Some(*key);
                ledger.pending = Some(Write {
                    id,
                    peer: *key,
                    packet,
                });
                return Ok(Some(result));
            }
        }
        Ok(None)
    }

    pub(super) fn request_stop(&self) {
        self.stopping.store(true, Ordering::Release);
    }
    fn open(&self) -> Result<()> {
        if self.stopping.load(Ordering::Acquire) {
            Err("Original mesh platform writer is stopping".into())
        } else {
            Ok(())
        }
    }
    fn pending(&self) -> Result<Option<([u8; 32], DeviceMeshTunWrite)>> {
        Ok(self
            .ledger
            .lock()
            .map_err(|_| "mesh writer ledger poisoned")?
            .pending
            .as_ref()
            .map(|write| {
                (
                    write.peer,
                    DeviceMeshTunWrite {
                        id: write.id,
                        bytes: write.packet.bytes().to_vec(),
                    },
                )
            }))
    }
    async fn validate(&self, service: &CenteralService, member: &Member) -> Result<bool> {
        let current = member.coordinator.native_binding(service).await?;
        match current {
            None => Ok(false),
            Some(current) if current == member.binding => Ok(true),
            Some(_) => {
                self.request_stop();
                Err("Mesh session, policy, generation or underlay changed".into())
            }
        }
    }
}
/// Resolve only within this original account/device catalog. The full catalog
/// participates in uniqueness before revoked/unenrolled eligibility is applied.
/// Used again after the final awaited authority observation: contention is not a
/// fresh answer, and this function never waits or grants access to a device.
pub(super) fn alias_device(
    service: &CenteralService,
    binding: &owner::NativeBinding,
    label: &str,
) -> std::result::Result<Option<[u8; 32]>, NameAnswer> {
    let state = service
        .state
        .try_lock()
        .map_err(|_| NameAnswer::Unavailable)?;
    if state.local_public_key != hex::encode(binding.account)
        || state.current_device_id != hex::encode(binding.local_device)
    {
        return Err(NameAnswer::Unavailable);
    }
    Ok(alias_in_catalog(&state.devices, label))
}
/// Non-awaiting final fence for a previously selected alias identity. The
/// caller must already have validated that selected member's original binding.
pub(super) fn checked_alias_answer(
    service: &CenteralService,
    binding: &owner::NativeBinding,
    label: &str,
    selected: Option<[u8; 32]>,
    answer: NameAnswer,
) -> NameAnswer {
    match alias_device(service, binding, label) {
        Ok(current) if current == selected => answer,
        _ => NameAnswer::Unavailable,
    }
}
fn alias_in_catalog(
    devices: &[centeral_sdk::protocol::DeviceRecord],
    label: &str,
) -> Option<[u8; 32]> {
    if alias_label(label).as_deref() != Some(label) {
        return None;
    }
    let mut matches = devices
        .iter()
        .filter(|device| alias_label(&device.name).as_deref() == Some(label));
    let selected = matches.next()?;
    // Tombstones and duplicate rows still occupy the name. Never transfer it
    // simply because one previously matching device became offline or revoked.
    if matches.next().is_some() || selected.revoked {
        return None;
    }
    let id = crate::service::decode_public_key(&selected.id).ok()?;
    if devices
        .iter()
        .filter(|device| crate::service::decode_public_key(&device.id).ok() == Some(id))
        .count()
        != 1
    {
        return None;
    }
    Some(id)
}

fn poll_start(keys: &[[u8; 32]], after: Option<[u8; 32]>) -> usize {
    after
        .and_then(|key| keys.iter().position(|current| *current > key))
        .unwrap_or(0)
}
#[cfg(test)]
impl PlatformPackets {
    pub(super) async fn answer_name_for_test(
        &self,
        service: &CenteralService,
        query: &[u8],
    ) -> Result<Vec<u8>> {
        let _io = self.io.lock().await;
        self.answer_name_locked(service, query).await
    }

    pub(super) async fn captured_for_test(
        service: &CenteralService,
        coordinator: Arc<coordinator::Coordinator>,
    ) -> Result<Arc<Self>> {
        let binding = coordinator
            .native_binding(service)
            .await?
            .ok_or("actual coordinator busy")?;
        let plan = DeviceMeshPacketPlan {
            local_address: local_address(&binding),
            peer_addresses: vec![(hex::encode(binding.peer_device), peer_address(&binding))],
            mtu: binding.agreement.mtu,
        };
        Ok(Arc::new(Self {
            plan,
            members: BTreeMap::from([(
                binding.peer_device,
                Member {
                    coordinator,
                    binding,
                },
            )]),
            stopping: AtomicBool::new(false),
            io: AsyncMutex::new(()),
            ledger: Mutex::new(Ledger::default()),
        }))
    }
    pub(super) async fn finish_test_writer(&self) -> Result<()> {
        self.join_writer().await
    }
    pub(super) fn test_unknown_pending(&self) -> Result<(u64, bool)> {
        let ledger = self.ledger.lock().map_err(|_| "writer ledger poisoned")?;
        Ok((ledger.unknown, ledger.pending.is_some()))
    }
}
fn local_address(binding: &owner::NativeBinding) -> Ipv4Addr {
    if binding.local_device == binding.agreement.initiator {
        binding.agreement.initiator_address
    } else {
        binding.agreement.responder_address
    }
}
fn peer_address(binding: &owner::NativeBinding) -> Ipv4Addr {
    if binding.peer_device == binding.agreement.initiator {
        binding.agreement.initiator_address
    } else {
        binding.agreement.responder_address
    }
}
impl super::caller::DeviceMeshController {
    /// Explicit platform enrollment after ordinary VPN consent. The returned
    /// route plan is not native readiness and performs no platform operation.
    pub async fn packet_lease(&self, devices: &[String]) -> Result<DeviceMeshPacketLease> {
        if devices.is_empty()
            || devices.len() > MAX_PEERS
            || devices.windows(2).any(|v| v[0] >= v[1])
        {
            return Err("Choose a bounded sorted set of distinct own devices".into());
        }
        let service = self.service(false)?;
        let _control = service.mesh.caller_control.lock().await;
        let (epoch, selected) = {
            let slot = service
                .mesh
                .inner
                .lock()
                .map_err(|_| "mesh slot poisoned")?;
            if slot.stopped || slot.debt.is_some() || slot.platform.is_some() {
                return Err("Original mesh platform ownership must finish first".into());
            }
            #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
            if slot.native.is_some() {
                return Err("Linux mesh helper already owns this account".into());
            }
            let selected = devices
                .iter()
                .map(|device| {
                    let key: [u8; 32] = hex::decode(device)
                        .map_err(|_| "Invalid mesh device")?
                        .try_into()
                        .map_err(|_| "Invalid mesh device length")?;
                    let coordinator = slot
                        .coordinators
                        .get(&key)
                        .cloned()
                        .ok_or("Device has no retained mesh coordinator")?;
                    Ok((key, coordinator))
                })
                .collect::<Result<Vec<_>>>()?;
            (slot.caller_epoch, selected)
        };
        let mut members = BTreeMap::new();
        for (key, coordinator) in selected {
            let binding = coordinator
                .native_binding(service)
                .await?
                .ok_or("Mesh negotiation is not ready")?;
            if binding.peer_device != key {
                return Err("Mesh peer binding changed".into());
            }
            members.insert(
                key,
                Member {
                    coordinator,
                    binding,
                },
            );
        }
        let first = &members.first_key_value().ok_or("No mesh peers")?.1.binding;
        let mut plan = DeviceMeshPacketPlan {
            local_address: local_address(first),
            peer_addresses: vec![],
            mtu: first.agreement.mtu,
        };
        for (key, member) in &members {
            let binding = &member.binding;
            if binding.account != first.account
                || binding.local_device != first.local_device
                || binding.provider_instance != first.provider_instance
                || binding.policy_revision != first.policy_revision
                || local_address(binding) != plan.local_address
                || binding.agreement.mtu != plan.mtu
            {
                return Err("Mesh peers do not share the same account host and MTU".into());
            }
            let peer = peer_address(binding);
            if peer == plan.local_address
                || plan
                    .peer_addresses
                    .iter()
                    .any(|(_, address)| *address == peer)
            {
                return Err("Mesh host address collision".into());
            }
            plan.peer_addresses.push((hex::encode(key), peer));
        }
        for member in members.values() {
            if member.binding.underlays.iter().any(|address| {
                *address == std::net::IpAddr::V4(plan.local_address)
                    || plan
                        .peer_addresses
                        .iter()
                        .any(|(_, peer)| *address == std::net::IpAddr::V4(*peer))
            }) {
                return Err("Mesh host route overlaps an actual transport underlay".into());
            }
        }
        let owner = Arc::new(PlatformPackets {
            plan,
            members,
            stopping: AtomicBool::new(false),
            io: AsyncMutex::new(()),
            ledger: Mutex::new(Ledger::default()),
        });
        let mut slot = service
            .mesh
            .inner
            .lock()
            .map_err(|_| "mesh slot poisoned")?;
        if slot.stopped || slot.caller_epoch != epoch || slot.platform.is_some() {
            return Err("Mesh enrollment cancelled".into());
        }
        #[cfg(all(target_os = "linux", feature = "linux-vpn"))]
        if slot.native.is_some() {
            return Err("Linux native ownership changed during packet enrollment".into());
        }
        slot.platform = Some(owner.clone());
        Ok(DeviceMeshPacketLease {
            controller: self.clone(),
            owner,
        })
    }
}
impl Slot {
    /// Fail pending instead of waiting for a writer which the platform has not
    /// joined. This runs before coordinator drain, which owns packet counts.
    pub(super) async fn stop_platform(&self) -> Result<()> {
        let platform = self
            .inner
            .lock()
            .map_err(|_| "mesh slot poisoned")?
            .platform
            .clone();
        let Some(platform) = platform else {
            return Ok(());
        };
        platform.request_stop();
        let _io = platform.io.lock().await;
        if !platform
            .ledger
            .lock()
            .map_err(|_| "mesh writer ledger poisoned")?
            .writer_joined
        {
            return Err(
                "Original platform TUN writer has not joined; cleanup remains pending".into(),
            );
        }
        let mut slot = self.inner.lock().map_err(|_| "mesh slot poisoned")?;
        if slot
            .platform
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &platform))
        {
            slot.platform.take();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn alias_catalog_counts_tombstones_and_rejects_duplicate_or_invalid_identities() {
        let device = centeral_sdk::protocol::DeviceRecord {
            id: hex::encode([1; 32]),
            name: "Work-Laptop".into(),
            platform: "linux".into(),
            added_at: 1,
            last_seen_at: 1,
            current: false,
            revoked: false,
        };
        assert_eq!(
            alias_in_catalog(std::slice::from_ref(&device), "work-laptop"),
            Some([1; 32])
        );
        let mut other = device.clone();
        other.id = hex::encode([2; 32]);
        other.name = "WORK-LAPTOP".into();
        other.revoked = true;
        assert_eq!(
            alias_in_catalog(&[device.clone(), other.clone()], "work-laptop"),
            None
        );
        assert_eq!(alias_in_catalog(&[other], "work-laptop"), None);
        assert_eq!(
            alias_in_catalog(&[device.clone(), device.clone()], "work-laptop"),
            None
        );
        let mut renamed_duplicate = device.clone();
        renamed_duplicate.name = "Another-name".into();
        assert_eq!(
            alias_in_catalog(&[device.clone(), renamed_duplicate], "work-laptop"),
            None
        );
        let mut invalid = device.clone();
        invalid.id = "invalid".into();
        assert_eq!(alias_in_catalog(&[invalid], "work-laptop"), None);
        let mut renamed = device;
        renamed.name = "Renamed".into();
        assert_eq!(
            alias_in_catalog(std::slice::from_ref(&renamed), "work-laptop"),
            None
        );
        assert_eq!(alias_in_catalog(&[renamed], "renamed"), Some([1; 32]));
    }
    #[test]
    fn continuously_backlogged_first_peer_cannot_starve_second_peer() {
        let keys = [[1; 32], [2; 32]];
        let mut queues = [
            std::collections::VecDeque::from([1; 8]),
            std::collections::VecDeque::from([2; 8]),
        ];
        let mut next = None;
        let mut consumed = [0; 2];
        for _ in 0..12 {
            let start = poll_start(&keys, next);
            for index in (0..2).cycle().skip(start).take(2) {
                if queues[index].pop_front().is_some() {
                    consumed[index] += 1;
                    queues[0].push_back(1); // the first peer never becomes empty
                    next = Some(keys[index]);
                    break;
                }
            }
        }
        assert_eq!(consumed, [6, 6]);
    }
}
