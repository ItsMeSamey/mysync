//! Account-owned, ephemeral mDNS records. Discovery is not transport authority.
//! A previously revoked holder of the unchanged account seed can decrypt local
//! discovery metadata; its signature/roster cannot authorize a connection.
use super::{xchacha_decrypt_detached, xchacha_encrypt_detached};
use blake2::{Blake2b512, Digest};
use chacha20poly1305::{XChaCha20Poly1305, aead::KeyInit};
use ed25519_dalek::{Signature, VerifyingKey};
use mdns_sd::{
    DaemonStatus, IfKind, ResolvedService, ServiceDaemon, ServiceEvent, ServiceInfo, TxtProperty,
};
use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr, SocketAddrV4},
    time::{Duration, Instant},
};

pub(super) const SERVICE: &str = "_mysync._udp.local.";
pub(super) type RetiredHint = ([u8; 32], [u8; 24]);
const DOMAIN: &[u8] = b"mysync/lan-discovery/record/v1";
const KEY_DOMAIN: &[u8] = b"mysync/lan-discovery/key/v1";
const VERSION: u8 = 1;
const MAX_ADDRS: usize = 4;
pub(super) const LIFE: u64 = 120;
const MAX_FUTURE_SKEW: u64 = 30;
const BODY_FIXED: usize = 32 + 2 + 8 + 1;
const SIG_LEN: usize = 64;
const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
const MAX_RECORD: usize = 1 + NONCE_LEN + BODY_FIXED + 4 * MAX_ADDRS + SIG_LEN + TAG_LEN;
const MIN_RECORD: usize = 1 + NONCE_LEN + BODY_FIXED + 4 + SIG_LEN + TAG_LEN;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct LocalInterface {
    pub index: u32,
    pub name: String,
    pub addr: Ipv4Addr,
    pub mask: Ipv4Addr,
    pub broadcast: Option<Ipv4Addr>,
}

impl LocalInterface {
    fn contains(&self, address: Ipv4Addr) -> bool {
        if !eligible_address(address) || !eligible_address(self.addr) || self.index == 0 {
            return false;
        }
        if self.addr.is_loopback() || address.is_loopback() {
            return self.addr.is_loopback() && address.is_loopback();
        }
        let mask = u32::from(self.mask);
        // Reject missing/host-only masks and directed network/broadcast addresses.
        let net = u32::from(self.addr) & mask;
        let candidate = u32::from(address);
        mask != 0
            && mask != u32::MAX
            && (candidate & mask) == net
            && candidate != net
            && candidate != (net | !mask)
            && self.broadcast != Some(address)
    }
}

fn eligible_address(a: Ipv4Addr) -> bool {
    (a.is_private() || a.is_link_local() || a.is_loopback())
        && !a.is_unspecified()
        && !a.is_multicast()
        && !a.is_broadcast()
}

pub(super) fn local_interfaces() -> std::io::Result<Vec<LocalInterface>> {
    use if_addrs::IfAddr;
    Ok(if_addrs::get_if_addrs()?
        .into_iter()
        .filter_map(|iface| {
            if iface.is_p2p() || (!iface.is_loopback() && !iface.is_oper_up()) {
                return None;
            }
            let index = iface.index?;
            let IfAddr::V4(v4) = iface.addr else {
                return None;
            };
            eligible_address(v4.ip).then_some(LocalInterface {
                index,
                name: iface.name,
                addr: v4.ip,
                mask: v4.netmask,
                broadcast: v4.broadcast,
            })
        })
        .collect())
}

pub(super) fn instance_name(nonce: &[u8; 12]) -> String {
    format!("m{}", hex::encode(nonce))
}

fn fullname(instance: &str) -> Option<String> {
    if instance.len() != 25
        || !instance.starts_with('m')
        || !instance.as_bytes()[1..]
            .iter()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
    {
        return None;
    }
    Some(format!("{instance}.{SERVICE}"))
}

fn discovery_key(seed: &[u8; 32]) -> [u8; 32] {
    let mut h = Blake2b512::new();
    h.update(KEY_DOMAIN);
    h.update(seed);
    h.finalize()[..32].try_into().expect("fixed digest")
}

fn aad(name: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(DOMAIN.len() + 1 + name.len());
    bytes.extend_from_slice(DOMAIN);
    bytes.push(VERSION);
    bytes.extend_from_slice(name.as_bytes());
    bytes
}

fn signature_input(aad: &[u8], nonce: &[u8; NONCE_LEN], body: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(aad.len() + NONCE_LEN + body.len());
    bytes.extend_from_slice(aad);
    bytes.extend_from_slice(nonce);
    bytes.extend_from_slice(body);
    bytes
}

fn canonical_addresses(addresses: &[Ipv4Addr]) -> Option<Vec<Ipv4Addr>> {
    if addresses.is_empty()
        || addresses.len() > MAX_ADDRS
        || !addresses.iter().copied().all(eligible_address)
    {
        return None;
    }
    let mut result = addresses.to_vec();
    result.sort_unstable();
    result.dedup();
    (result.len() == addresses.len()).then_some(result)
}

/// The signer must be the current transport key, never the account signing key.
/// Callers obtain addresses/port from the original live transport owner.
pub(super) fn seal(
    seed: &[u8; 32],
    instance: &str,
    device: [u8; 32],
    issued: u64,
    port: u16,
    addresses: &[Ipv4Addr],
    sign: impl FnOnce(&[u8]) -> [u8; SIG_LEN],
) -> Option<Vec<u8>> {
    seal_with_nonce(
        seed,
        instance,
        rand::random(),
        device,
        issued,
        port,
        addresses,
        sign,
    )
}

fn seal_with_nonce(
    seed: &[u8; 32],
    instance: &str,
    nonce: [u8; NONCE_LEN],
    device: [u8; 32],
    issued: u64,
    port: u16,
    addresses: &[Ipv4Addr],
    sign: impl FnOnce(&[u8]) -> [u8; SIG_LEN],
) -> Option<Vec<u8>> {
    if port == 0 || issued.checked_add(LIFE).is_none() {
        return None;
    }
    let name = fullname(instance)?;
    let addresses = canonical_addresses(addresses)?;
    let mut body = Vec::with_capacity(BODY_FIXED + MAX_ADDRS * 4 + SIG_LEN);
    body.extend_from_slice(&device);
    body.extend_from_slice(&port.to_be_bytes());
    body.extend_from_slice(&issued.to_be_bytes());
    body.push(addresses.len() as u8);
    for address in addresses {
        body.extend_from_slice(&address.octets());
    }
    let aad = aad(&name);
    let msg = signature_input(&aad, &nonce, &body);
    let signature = sign(&msg);
    if !VerifyingKey::from_bytes(&device)
        .ok()?
        .verify_strict(&msg, &Signature::from_bytes(&signature))
        .is_ok()
    {
        return None;
    }
    body.extend_from_slice(&signature);
    let key = discovery_key(seed);
    let cipher = XChaCha20Poly1305::new((&key).into());
    let tag = xchacha_encrypt_detached(&cipher, &nonce, &aad, &mut body).ok()?;
    let mut wire = Vec::with_capacity(1 + NONCE_LEN + body.len() + TAG_LEN);
    wire.push(VERSION);
    wire.extend_from_slice(&nonce);
    wire.extend_from_slice(&body);
    wire.extend_from_slice(&tag);
    Some(wire)
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct VerifiedHint {
    pub device: [u8; 32],
    pub revision: [u8; NONCE_LEN],
    pub issued: u64,
    pub expires: Instant,
    pub endpoints: Vec<SocketAddrV4>,
    pub instance: String,
}

/// No raw parsing errors are surfaced: malformed, foreign or untrusted
/// advertisements are simply ineligible, not trusted network state.
pub(super) fn open(
    seed: &[u8; 32],
    local_device: [u8; 32],
    trusted: impl Fn(&[u8; 32]) -> bool,
    name: &str,
    wire: &[u8],
    port: u16,
    addresses: &[(Ipv4Addr, u32)],
    interfaces: &[LocalInterface],
    now_wall: u64,
    now: Instant,
) -> Option<VerifiedHint> {
    let instance = name.strip_suffix(&format!(".{SERVICE}"))?;
    if fullname(instance)?.as_str() != name
        || port == 0
        || !(MIN_RECORD..=MAX_RECORD).contains(&wire.len())
        || wire[0] != VERSION
    {
        return None;
    }
    let nonce: [u8; NONCE_LEN] = wire[1..1 + NONCE_LEN].try_into().ok()?;
    let mut body = wire[1 + NONCE_LEN..wire.len() - TAG_LEN].to_vec();
    let tag: [u8; TAG_LEN] = wire[wire.len() - TAG_LEN..].try_into().ok()?;
    let aad = aad(name);
    let key = discovery_key(seed);
    let cipher = XChaCha20Poly1305::new((&key).into());
    xchacha_decrypt_detached(&cipher, &nonce, &aad, &mut body, &tag).ok()?;
    let count = usize::from(*body.get(BODY_FIXED - 1)?);
    if !(1..=MAX_ADDRS).contains(&count) || body.len() != BODY_FIXED + 4 * count + SIG_LEN {
        return None;
    }
    let device: [u8; 32] = body[..32].try_into().ok()?;
    if device == local_device
        || !trusted(&device)
        || u16::from_be_bytes(body[32..34].try_into().ok()?) != port
    {
        return None;
    }
    let issued = u64::from_be_bytes(body[34..42].try_into().ok()?);
    let expiry = issued.checked_add(LIFE)?;
    if issued > now_wall.checked_add(MAX_FUTURE_SKEW)? || expiry <= now_wall {
        return None;
    }
    let signed_len = BODY_FIXED + 4 * count;
    let signature: [u8; SIG_LEN] = body[signed_len..].try_into().ok()?;
    let msg = signature_input(&aad, &nonce, &body[..signed_len]);
    VerifyingKey::from_bytes(&device)
        .ok()?
        .verify_strict(&msg, &Signature::from_bytes(&signature))
        .ok()?;
    let claimed: Vec<_> = body[BODY_FIXED..signed_len]
        .chunks_exact(4)
        .map(|bytes| Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]))
        .collect();
    if canonical_addresses(&claimed)? != claimed {
        return None;
    }
    let endpoints: Vec<_> = claimed
        .into_iter()
        .filter(|address| {
            addresses.iter().any(|(found, index)| {
                found == address
                    && interfaces
                        .iter()
                        .any(|iface| iface.index == *index && iface.contains(*address))
            })
        })
        .map(|address| SocketAddrV4::new(address, port))
        .collect();
    if endpoints.is_empty() {
        return None;
    }
    Some(VerifiedHint {
        device,
        revision: nonce,
        issued,
        expires: now + Duration::from_secs((expiry - now_wall).min(LIFE)),
        endpoints,
        instance: name.to_string(),
    })
}

pub(super) fn open_resolved(
    seed: &[u8; 32],
    local_device: [u8; 32],
    trusted: impl Fn(&[u8; 32]) -> bool,
    service: &ResolvedService,
    interfaces: &[LocalInterface],
    now_wall: u64,
    now: Instant,
) -> Option<VerifiedHint> {
    if service.ty_domain != SERVICE || !service.is_valid() {
        return None;
    }
    let wire = service.get_property_val("v")??;
    // Bound actual pre-verification work even if a hostile peer advertises
    // many unrelated addresses/interface IDs.
    if service.addresses.len() > 16 {
        return None;
    }
    let mut addresses = Vec::new();
    for scoped in service.get_addresses() {
        if let mdns_sd::ScopedIp::V4(v4) = scoped {
            if v4.interface_ids().len() > 16 {
                return None;
            }
            for iface in v4.interface_ids() {
                addresses.push((*v4.addr(), iface.index));
            }
        }
    }
    open(
        seed,
        local_device,
        trusted,
        service.get_fullname(),
        wire,
        service.get_port(),
        &addresses,
        interfaces,
        now_wall,
        now,
    )
}

/// One live candidate per trusted roster identity. Retain a tombstone for
/// that revision until its signed lifetime expires; a removed cached record
/// cannot be resurrected merely by repeated mDNS cache events.
#[derive(Default)]
pub(super) struct HintBook {
    records: BTreeMap<[u8; 32], (VerifiedHint, bool)>,
}
impl HintBook {
    pub fn next_expiry(&self) -> Option<Instant> {
        self.records.values().map(|(hint, _)| hint.expires).min()
    }

    /// Revalidate against the unchanged original native-link snapshot and
    /// current roster before re-admitting the exact still-live signed record.
    /// Never extend expiry or resurrect a removed hint.
    pub fn live_hints(
        &self,
        trusted: impl Fn(&[u8; 32]) -> bool,
        now: Instant,
    ) -> Vec<VerifiedHint> {
        self.records
            .iter()
            .filter(|(peer, (hint, live))| *live && hint.expires > now && trusted(peer))
            .map(|(_, (hint, _))| hint.clone())
            .collect()
    }

    pub fn accept(
        &mut self,
        hint: VerifiedHint,
        trusted: impl Fn(&[u8; 32]) -> bool,
        now: Instant,
    ) -> bool {
        if hint.expires <= now || !trusted(&hint.device) {
            return false;
        }
        if let Some((old, _)) = self
            .records
            .get(&hint.device)
            .filter(|(old, _)| old.expires > now)
        {
            // Same revision, older issue time, and distinct same-second
            // records cannot supersede the currently known owner. Every
            // fresh revision needs its own random instance: mDNS removal
            // events have only a name and cannot be revision-attributed.
            if hint.revision == old.revision
                || hint.issued <= old.issued
                || hint.instance == old.instance
            {
                return false;
            }
        }
        self.records.insert(hint.device, (hint, true));
        true
    }
    pub fn remove_instance(&mut self, instance: &str) -> Vec<RetiredHint> {
        self.records
            .iter_mut()
            .filter_map(|(peer, (hint, live))| {
                if *live && hint.instance == instance {
                    *live = false;
                    Some((*peer, hint.revision))
                } else {
                    None
                }
            })
            .collect()
    }
    pub fn retire_ineligible(
        &mut self,
        trusted: impl Fn(&[u8; 32]) -> bool,
        now: Instant,
    ) -> Vec<RetiredHint> {
        let mut retired = Vec::new();
        self.records.retain(|peer, (hint, live)| {
            let keep = hint.expires > now && trusted(peer);
            if !keep && *live {
                retired.push((*peer, hint.revision));
            }
            keep
        });
        retired
    }
    pub fn invalidate_network(&mut self) -> Vec<RetiredHint> {
        self.records
            .iter_mut()
            .filter_map(|(peer, (hint, live))| {
                if *live {
                    *live = false;
                    Some((*peer, hint.revision))
                } else {
                    None
                }
            })
            .collect()
    }
}

/// Explicit owner: allocate without publishing; caller retains this object
/// across all fallible configure/register/browse operations and retirement.
/// mdns-sd's shutdown acknowledgement settles its command/goodbye cleanup;
/// it does not expose a JoinHandle, so this is deliberately not a claim of
/// operating-system thread join.
pub(super) struct DiscoveryOwner {
    daemon: ServiceDaemon,
    browse: Option<mdns_sd::Receiver<ServiceEvent>>,
    monitor: Option<mdns_sd::Receiver<mdns_sd::DaemonEvent>>,
    retirement: Option<mdns_sd::Receiver<DaemonStatus>>,
    retired: bool,
    configured: bool,
    interface_indices: std::collections::BTreeSet<u32>,
}
impl DiscoveryOwner {
    pub fn new() -> mdns_sd::Result<Self> {
        Ok(Self {
            daemon: ServiceDaemon::new()?,
            browse: None,
            monitor: None,
            retirement: None,
            retired: false,
            configured: false,
            interface_indices: Default::default(),
        })
    }
    pub fn configure(&mut self, interfaces: &[LocalInterface]) -> mdns_sd::Result<()> {
        if self.configured || self.retirement.is_some() || self.retired || interfaces.is_empty() {
            return Err(mdns_sd::Error::Msg(
                "discovery interface owner must be fresh".into(),
            ));
        }
        let indices: std::collections::BTreeSet<_> =
            interfaces.iter().map(|iface| iface.index).collect();
        if indices.contains(&0) {
            return Err(mdns_sd::Error::Msg("invalid discovery interface".into()));
        }
        // The library retains selector commands. Configure only once, even
        // on partial command failure; the exact owner must then retire.
        self.configured = true;
        self.daemon.disable_interface(IfKind::All)?;
        for index in &indices {
            self.daemon.enable_interface(IfKind::IndexV4(*index))?;
        }
        self.monitor = Some(self.daemon.monitor()?);
        self.interface_indices = indices;
        Ok(())
    }
    pub fn browse(&mut self) -> mdns_sd::Result<()> {
        if self.interface_indices.is_empty() || self.retirement.is_some() || self.retired {
            return Err(mdns_sd::Error::Msg(
                "discovery interface owner unavailable".into(),
            ));
        }
        if self.browse.is_none() {
            self.browse = Some(self.daemon.browse(SERVICE)?);
        }
        Ok(())
    }
    pub async fn next(&self) -> Option<ServiceEvent> {
        self.browse.as_ref()?.recv_async().await.ok()
    }
    pub async fn next_monitor(&self) -> Option<mdns_sd::DaemonEvent> {
        self.monitor.as_ref()?.recv_async().await.ok()
    }
    pub fn publish(
        &self,
        instance: &str,
        wire: &[u8],
        port: u16,
        interfaces: &[LocalInterface],
    ) -> mdns_sd::Result<String> {
        let name = fullname(instance)
            .ok_or_else(|| mdns_sd::Error::Msg("invalid discovery instance".into()))?;
        if !(MIN_RECORD..=MAX_RECORD).contains(&wire.len())
            || port == 0
            || interfaces.is_empty()
            || interfaces.len() > MAX_ADDRS
            || self.retirement.is_some()
            || self.retired
            || interfaces
                .iter()
                .any(|iface| !self.interface_indices.contains(&iface.index))
        {
            return Err(mdns_sd::Error::Msg("invalid discovery publication".into()));
        }
        let ips: Vec<IpAddr> = interfaces
            .iter()
            .map(|iface| IpAddr::V4(iface.addr))
            .collect();
        let mut info = ServiceInfo::new(
            SERVICE,
            instance,
            &format!("{instance}.local."),
            ips.as_slice(),
            port,
            vec![TxtProperty::from(("v", wire))],
        )?;
        info.set_interfaces(
            interfaces
                .iter()
                .map(|iface| IfKind::IndexV4(iface.index))
                .collect(),
        );
        self.daemon.register(info)?;
        Ok(name)
    }
    /// Observe an actual daemon announcement for this exact random name,
    /// not merely an accepted command. All unrelated monitor payloads stay
    /// private and are discarded; conflict/timeout retires the epoch.
    pub async fn wait_published(&self, name: &str) -> mdns_sd::Result<()> {
        let monitor = self
            .monitor
            .as_ref()
            .ok_or_else(|| mdns_sd::Error::Msg("discovery monitor unavailable".into()))?;
        loop {
            match monitor.recv_async().await {
                Ok(mdns_sd::DaemonEvent::Announce(found, _))
                    if found.eq_ignore_ascii_case(name) =>
                {
                    return Ok(());
                }
                Ok(mdns_sd::DaemonEvent::NameChange(change))
                    if change.original.eq_ignore_ascii_case(name) =>
                {
                    return Err(mdns_sd::Error::Msg("discovery name conflict".into()));
                }
                Ok(_) => {}
                Err(_) => return Err(mdns_sd::Error::Msg("discovery monitor stopped".into())),
            }
        }
    }

    pub async fn withdraw(&self, name: &str) -> mdns_sd::Result<()> {
        let rx = self.daemon.unregister(name)?;
        match rx.recv_async().await {
            Ok(mdns_sd::UnregisterStatus::OK | mdns_sd::UnregisterStatus::NotFound) => Ok(()),
            Err(_) => Err(mdns_sd::Error::Msg(
                "discovery unregister unresolved".into(),
            )),
        }
    }
    pub async fn retire(&mut self) -> mdns_sd::Result<()> {
        if self.retired {
            return Ok(());
        }
        if self.retirement.is_none() {
            self.retirement = Some(self.daemon.shutdown()?);
            self.browse = None;
            self.monitor = None;
        }
        match self
            .retirement
            .as_ref()
            .expect("retirement owner")
            .recv_async()
            .await
        {
            Ok(DaemonStatus::Shutdown) => {
                self.retired = true;
                Ok(())
            }
            _ => Err(mdns_sd::Error::Msg("discovery shutdown unresolved".into())),
        }
    }
}
impl Drop for DiscoveryOwner {
    fn drop(&mut self) {
        // Best effort only for unwinding; normal runtime retirement must
        // explicitly retain and await retire() before replacing its owner.
        if !self.retired && self.retirement.is_none() {
            let _ = self.daemon.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    const SEED: [u8; 32] = [77; 32];
    fn signed(instance: &str, nonce: [u8; 24], issued: u64, ip: Ipv4Addr) -> ([u8; 32], Vec<u8>) {
        let key = SigningKey::from_bytes(&[91; 32]);
        (
            key.verifying_key().to_bytes(),
            seal_with_nonce(
                &SEED,
                instance,
                nonce,
                key.verifying_key().to_bytes(),
                issued,
                22001,
                &[ip],
                |msg| key.sign(msg).to_bytes(),
            )
            .unwrap(),
        )
    }
    fn local() -> LocalInterface {
        LocalInterface {
            index: 3,
            name: "owned-fixture".into(),
            addr: Ipv4Addr::new(192, 168, 2, 10),
            mask: Ipv4Addr::new(255, 255, 255, 0),
            broadcast: Some(Ipv4Addr::new(192, 168, 2, 255)),
        }
    }
    #[test]
    fn exact_record_scope_and_tamper() {
        let instance = instance_name(&[1; 12]);
        let name = fullname(&instance).unwrap();
        let remote = Ipv4Addr::new(192, 168, 2, 11);
        let (peer, wire) = signed(&instance, [2; 24], 1000, remote);
        let now = Instant::now();
        let resolve =
            |seed: &[u8; 32], name: &str, wire: &[u8], port, indexes: &[(Ipv4Addr, u32)], at| {
                open(
                    seed,
                    [0; 32],
                    |p| p == &peer,
                    name,
                    wire,
                    port,
                    indexes,
                    &[local()],
                    at,
                    now,
                )
            };
        let hint = resolve(&SEED, &name, &wire, 22001, &[(remote, 3)], 1010).unwrap();
        assert_eq!(hint.device, peer);
        assert_eq!(hint.endpoints, vec![SocketAddrV4::new(remote, 22001)]);
        assert_eq!(hint.expires, now + Duration::from_secs(110));
        assert!(!wire.windows(32).any(|x| x == peer));
        let mut corrupt = wire.clone();
        corrupt[40] ^= 1;
        assert!(resolve(&SEED, &name, &corrupt, 22001, &[(remote, 3)], 1010).is_none());
        assert!(resolve(&[78; 32], &name, &wire, 22001, &[(remote, 3)], 1010).is_none());
        assert!(
            resolve(
                &SEED,
                &fullname(&instance_name(&[9; 12])).unwrap(),
                &wire,
                22001,
                &[(remote, 3)],
                1010
            )
            .is_none()
        );
        assert!(resolve(&SEED, &name, &wire, 22002, &[(remote, 3)], 1010).is_none());
        assert!(resolve(&SEED, &name, &wire, 22001, &[(remote, 4)], 1010).is_none());
        assert!(
            resolve(
                &SEED,
                &name,
                &wire,
                22001,
                &[(Ipv4Addr::new(192, 168, 2, 12), 3)],
                1010
            )
            .is_none()
        );
        assert!(resolve(&SEED, &name, &wire, 22001, &[(remote, 3)], 969).is_none());
        assert!(resolve(&SEED, &name, &wire, 22001, &[(remote, 3)], 1120).is_none());
        assert!(
            open(
                &SEED,
                peer,
                |_| true,
                &name,
                &wire,
                22001,
                &[(remote, 3)],
                &[local()],
                1010,
                now
            )
            .is_none()
        );
        assert!(
            open(
                &SEED,
                [0; 32],
                |_| false,
                &name,
                &wire,
                22001,
                &[(remote, 3)],
                &[local()],
                1010,
                now
            )
            .is_none()
        );
    }
    #[test]
    fn same_account_seed_cannot_forge_other_device_signature() {
        let key = SigningKey::from_bytes(&[91; 32]);
        let wrong = SigningKey::from_bytes(&[92; 32]);
        assert!(
            seal_with_nonce(
                &SEED,
                &instance_name(&[1; 12]),
                [2; 24],
                key.verifying_key().to_bytes(),
                1000,
                22001,
                &[Ipv4Addr::LOCALHOST],
                |msg| wrong.sign(msg).to_bytes()
            )
            .is_none()
        );
    }
    #[test]
    fn signed_foreign_subnet_public_and_broadcast_are_ineligible() {
        let instance = instance_name(&[1; 12]);
        let name = fullname(&instance).unwrap();
        let now = Instant::now();
        for ip in [
            Ipv4Addr::new(192, 168, 3, 11),
            Ipv4Addr::new(192, 168, 2, 255),
            Ipv4Addr::new(192, 168, 2, 0),
            Ipv4Addr::LOCALHOST,
        ] {
            let (peer, wire) = signed(&instance, [3; 24], 1000, ip);
            assert!(
                open(
                    &SEED,
                    [0; 32],
                    |p| p == &peer,
                    &name,
                    &wire,
                    22001,
                    &[(ip, 3)],
                    &[local()],
                    1010,
                    now
                )
                .is_none()
            );
        }
        let key = SigningKey::from_bytes(&[91; 32]);
        for ip in [
            Ipv4Addr::new(8, 8, 8, 8),
            Ipv4Addr::new(224, 0, 0, 251),
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::BROADCAST,
        ] {
            assert!(
                seal_with_nonce(
                    &SEED,
                    &instance,
                    [3; 24],
                    key.verifying_key().to_bytes(),
                    1000,
                    22001,
                    &[ip],
                    |msg| key.sign(msg).to_bytes()
                )
                .is_none()
            );
        }
    }
    #[test]
    fn stale_remove_and_network_invalidation_do_not_resurrect() {
        let instance = instance_name(&[1; 12]);
        let name = fullname(&instance).unwrap();
        let now = Instant::now();
        let remote = Ipv4Addr::new(192, 168, 2, 11);
        let (peer, wire) = signed(&instance, [2; 24], 1000, remote);
        let hint = open(
            &SEED,
            [0; 32],
            |_| true,
            &name,
            &wire,
            22001,
            &[(remote, 3)],
            &[local()],
            1010,
            now,
        )
        .unwrap();
        let mut book = HintBook::default();
        assert!(book.accept(hint.clone(), |_| true, now));
        let live = book.live_hints(|key| key == &peer, now + Duration::from_secs(1));
        assert_eq!(live.len(), 1);
        assert!(live[0] == hint);
        assert_eq!(live[0].expires, hint.expires);
        assert!(book.live_hints(|_| false, now).is_empty());
        assert!(book.live_hints(|_| true, hint.expires).is_empty());
        assert_eq!(book.remove_instance(&name), vec![(peer, [2; 24])]);
        assert!(book.live_hints(|_| true, now).is_empty());
        assert!(!book.accept(hint.clone(), |_| true, now));
        let next_instance = instance_name(&[4; 12]);
        let next_name = fullname(&next_instance).unwrap();
        let (_, wire2) = signed(&next_instance, [3; 24], 1001, remote);
        let next = open(
            &SEED,
            [0; 32],
            |_| true,
            &next_name,
            &wire2,
            22001,
            &[(remote, 3)],
            &[local()],
            1010,
            now,
        )
        .unwrap();
        assert!(book.accept(next.clone(), |_| true, now));
        assert!(book.remove_instance(&name).is_empty());
        assert_eq!(book.invalidate_network(), vec![(peer, [3; 24])]);
        assert!(book.live_hints(|_| true, now).is_empty());
        assert!(!book.accept(next, |_| true, now));
        assert!(!book.accept(hint, |_| false, now));
    }
}
