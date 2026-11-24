//! Proposed mesh address and endpoint-packet core, not a session or OS authority.
//! No module/export is installed by this private candidate. Store writes, linked-device
//! checks, route ownership and packet-session generation checks belong to the Provider.
#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::net::Ipv4Addr;

const VERSION: u8 = 1;
const MAX_DEVICES: usize = 4096;
const MAX_STORE_BYTES: usize = 1_048_576;
const ADDRESS_DOMAIN: &[u8] = b"centeral.device-mesh.ipv4.v1\0";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    InvalidStore,
    WrongAccount,
    AddressCollision,
    Revoked,
    UnknownDevice,
    Disabled,
    RevisionExhausted,
    Packet,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    device: [u8; 32],
    address: Ipv4Addr,
    revoked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireStore {
    version: u8,
    account: [u8; 32],
    revision: u64,
    enabled: bool,
    entries: Vec<Entry>,
}

/// Immutable validated candidate state. A successor is not effective until its
/// Provider owner durably commits it; serializing it does not install routes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AddressBook(WireStore);

impl AddressBook {
    /// Explicit first initialization only; missing/corrupt existing stores must
    /// never be replaced by calling this as a recovery fallback.
    pub(crate) fn create(account: [u8; 32]) -> Self {
        Self(WireStore {
            version: VERSION,
            account,
            revision: 1,
            enabled: false,
            entries: Vec::new(),
        })
    }

    pub(crate) fn decode(bytes: &[u8], expected_account: [u8; 32]) -> Result<Self, Error> {
        if bytes.len() > MAX_STORE_BYTES {
            return Err(Error::InvalidStore);
        }
        let store: WireStore = serde_json::from_slice(bytes).map_err(|_| Error::InvalidStore)?;
        if store.account != expected_account {
            return Err(Error::WrongAccount);
        }
        let result = Self(store);
        result.validate()?;
        Ok(result)
    }

    pub(crate) fn encode(&self) -> Result<Vec<u8>, Error> {
        self.validate()?;
        let bytes = serde_json::to_vec(&self.0).map_err(|_| Error::InvalidStore)?;
        if bytes.len() > MAX_STORE_BYTES {
            return Err(Error::InvalidStore);
        }
        Ok(bytes)
    }

    fn validate(&self) -> Result<(), Error> {
        if self.0.version != VERSION || self.0.revision == 0 || self.0.entries.len() > MAX_DEVICES {
            return Err(Error::InvalidStore);
        }
        let mut devices = BTreeSet::new();
        let mut addresses = BTreeSet::new();
        for entry in &self.0.entries {
            if !devices.insert(entry.device) {
                return Err(Error::InvalidStore);
            }
            if !addresses.insert(entry.address) {
                return Err(Error::AddressCollision);
            }
            if entry.address != candidate(self.0.account, entry.device) {
                return Err(Error::InvalidStore);
            }
        }
        Ok(())
    }

    pub(crate) fn revision(&self) -> u64 {
        self.0.revision
    }

    pub(crate) fn account(&self) -> [u8; 32] {
        self.0.account
    }
    pub(crate) fn enabled(&self) -> bool {
        self.0.enabled
    }
    pub(crate) fn devices(&self) -> impl Iterator<Item = ([u8; 32], bool)> + '_ {
        self.0
            .entries
            .iter()
            .map(|entry| (entry.device, entry.revoked))
    }

    pub(crate) fn follows(&self, previous: &Self) -> bool {
        self.0.account == previous.0.account
            && previous.0.revision.checked_add(1) == Some(self.0.revision)
            && previous.0.entries.iter().all(|old| {
                self.0.entries.iter().any(|new| {
                    new.device == old.device
                        && new.address == old.address
                        && (!old.revoked || new.revoked)
                })
            })
    }

    pub(crate) fn with_enabled(&self, enabled: bool) -> Result<Self, Error> {
        if self.0.enabled == enabled {
            return Ok(self.clone());
        }
        let mut next = self.successor()?;
        next.0.enabled = enabled;
        Ok(next)
    }

    /// Caller must first verify an exact linked device in this account. This
    /// deterministic mapping is comparison data, not enrollment or permission.
    pub(crate) fn with_device(&self, device: [u8; 32]) -> Result<Self, Error> {
        if let Some(entry) = self.0.entries.iter().find(|entry| entry.device == device) {
            return if entry.revoked {
                Err(Error::Revoked)
            } else {
                Ok(self.clone())
            };
        }
        if self.0.entries.len() == MAX_DEVICES {
            return Err(Error::InvalidStore);
        }
        let address = candidate(self.0.account, device);
        if self.0.entries.iter().any(|entry| entry.address == address) {
            return Err(Error::AddressCollision);
        }
        let mut next = self.successor()?;
        next.0.entries.push(Entry {
            device,
            address,
            revoked: false,
        });
        next.0.entries.sort_by_key(|entry| entry.device);
        Ok(next)
    }

    /// Retain the exact binding as a tombstone. Re-enabling mesh cannot revive it.
    pub(crate) fn with_revoked(&self, device: [u8; 32]) -> Result<Self, Error> {
        let index = self
            .0
            .entries
            .iter()
            .position(|entry| entry.device == device)
            .ok_or(Error::UnknownDevice)?;
        if self.0.entries[index].revoked {
            return Ok(self.clone());
        }
        let mut next = self.successor()?;
        next.0.entries[index].revoked = true;
        Ok(next)
    }

    fn successor(&self) -> Result<Self, Error> {
        let mut next = self.clone();
        next.0.revision = next
            .0
            .revision
            .checked_add(1)
            .ok_or(Error::RevisionExhausted)?;
        Ok(next)
    }

    pub(crate) fn address(&self, device: [u8; 32]) -> Result<Ipv4Addr, Error> {
        let entry = self
            .0
            .entries
            .iter()
            .find(|entry| entry.device == device)
            .ok_or(Error::UnknownDevice)?;
        if entry.revoked {
            Err(Error::Revoked)
        } else {
            Ok(entry.address)
        }
    }

    /// A local resolver candidate is comparison data, never a persistent address
    /// reservation. Retained tombstones occupy their addresses as well.
    pub(crate) fn name_address(&self, expected: Option<Ipv4Addr>) -> Result<Ipv4Addr, Error> {
        let available = |address: Ipv4Addr| {
            let bytes = address.octets();
            bytes[0] == 100
                && bytes[1] == 127
                && bytes[3] != 0
                && bytes[3] != 255
                && self.0.entries.iter().all(|entry| entry.address != address)
        };
        if let Some(address) = expected {
            return if available(address) {
                Ok(address)
            } else {
                Err(Error::AddressCollision)
            };
        }
        // One more candidate than the full table bound; no occupied/tombstoned
        // entry can consume a candidate twice. No global allocator is changed.
        (0..=MAX_DEVICES)
            .map(|index| Ipv4Addr::new(100, 127, (index / 254) as u8, (index % 254 + 1) as u8))
            .find(|address| available(*address))
            .ok_or(Error::AddressCollision)
    }

    pub(crate) fn packet_policy(
        &self,
        local: [u8; 32],
        remote: [u8; 32],
    ) -> Result<HostPacketPolicy, Error> {
        if !self.0.enabled {
            return Err(Error::Disabled);
        }
        if local == remote {
            return Err(Error::AddressCollision);
        }
        Ok(HostPacketPolicy {
            local: self.address(local)?,
            remote: self.address(remote)?,
            revision: self.0.revision,
        })
    }
}

fn candidate(account: [u8; 32], device: [u8; 32]) -> Ipv4Addr {
    let mut digest = Sha256::new();
    digest.update(ADDRESS_DOMAIN);
    digest.update(account);
    digest.update(device);
    let digest = digest.finalize();
    Ipv4Addr::new(100, 64 | (digest[0] & 63), digest[1], digest[2])
}

/// Exact endpoint filter only. It is intentionally not serializable and does
/// not authenticate a peer, read the live registry, or remain valid after a
/// revision/generation change. The packet owner must perform those checks first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct HostPacketPolicy {
    local: Ipv4Addr,
    remote: Ipv4Addr,
    revision: u64,
}

impl HostPacketPolicy {
    #[cfg(test)]
    pub(crate) fn local(&self) -> Ipv4Addr {
        self.local
    }
    #[cfg(test)]
    pub(crate) fn remote(&self) -> Ipv4Addr {
        self.remote
    }
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    /// First slice supports unfragmented IPv4 TCP, UDP and ICMP at fixed MTU1280.
    /// No source routes, options, transit, multicast, IPv6 or exit traffic.
    pub(crate) fn validate(&self, bytes: &[u8], incoming: bool) -> Result<(), Error> {
        if bytes.len() < 20
            || bytes.len() > 1280
            || bytes[0] != 0x45
            || usize::from(u16::from_be_bytes([bytes[2], bytes[3]])) != bytes.len()
            || u16::from_be_bytes([bytes[6], bytes[7]]) & 0xbfff != 0
            || bytes[8] == 0
            || !matches!(bytes[9], 1 | 6 | 17)
        {
            return Err(Error::Packet);
        }
        let source = Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]);
        let destination = Ipv4Addr::new(bytes[16], bytes[17], bytes[18], bytes[19]);
        let expected = if incoming {
            (self.remote, self.local)
        } else {
            (self.local, self.remote)
        };
        if (source, destination) != expected {
            return Err(Error::Packet);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> AddressBook {
        AddressBook::create([1; 32])
            .with_device([2; 32])
            .unwrap()
            .with_device([3; 32])
            .unwrap()
            .with_enabled(true)
            .unwrap()
    }

    #[test]
    fn local_name_address_rejects_full_table_entries_including_tombstones() {
        let mut device = [0; 32];
        device[1] = 2;
        let book = AddressBook::create([1; 32]).with_device(device).unwrap();
        let occupied = book.address(device).unwrap();
        assert_eq!(occupied, Ipv4Addr::new(100, 127, 112, 188));
        assert_eq!(
            book.name_address(Some(occupied)),
            Err(Error::AddressCollision)
        );
        let selected = book.name_address(None).unwrap();
        assert_ne!(selected, occupied);
        assert_eq!(book.name_address(Some(selected)), Ok(selected));
        let revoked = book.with_revoked(device).unwrap();
        assert!(revoked.address(device).is_err());
        assert_eq!(
            revoked.name_address(Some(occupied)),
            Err(Error::AddressCollision)
        );
        assert_eq!(revoked.name_address(Some(selected)), Ok(selected));
        for invalid in [
            Ipv4Addr::new(100, 126, 1, 1),
            Ipv4Addr::new(127, 0, 0, 1),
            Ipv4Addr::new(100, 127, 1, 0),
            Ipv4Addr::new(100, 127, 1, 255),
        ] {
            assert_eq!(
                book.name_address(Some(invalid)),
                Err(Error::AddressCollision)
            );
        }
    }

    #[test]
    fn codec_reopen_and_enable_cycles_preserve_exact_addresses() {
        let book = pair();
        let bytes = book.encode().unwrap();
        let reopened = AddressBook::decode(&bytes, [1; 32]).unwrap();
        assert_eq!(book, reopened);
        let enabled = reopened
            .with_enabled(false)
            .unwrap()
            .with_enabled(true)
            .unwrap();
        assert_eq!(enabled.address([2; 32]), book.address([2; 32]));
        assert_eq!(enabled.address([3; 32]), book.address([3; 32]));
        assert_eq!(enabled.revision(), book.revision() + 2);
        assert_eq!(book.encode().unwrap(), bytes);
    }

    #[test]
    fn revoked_address_history_survives_restart_and_never_reenrolls() {
        let book = pair().with_revoked([3; 32]).unwrap();
        let restarted = AddressBook::decode(&book.encode().unwrap(), [1; 32]).unwrap();
        assert_eq!(restarted.with_device([3; 32]), Err(Error::Revoked));
        assert_eq!(
            restarted.packet_policy([2; 32], [3; 32]),
            Err(Error::Revoked)
        );
        assert_eq!(restarted.with_revoked([3; 32]).unwrap(), restarted);
        assert_eq!(
            restarted
                .with_enabled(false)
                .unwrap()
                .with_enabled(true)
                .unwrap()
                .address([3; 32]),
            Err(Error::Revoked)
        );
    }

    #[test]
    fn saved_binding_corruption_unknown_version_and_wrong_account_do_not_initialize() {
        let bytes = pair().encode().unwrap();
        assert_eq!(
            AddressBook::decode(&bytes, [9; 32]),
            Err(Error::WrongAccount)
        );
        for field in ["version", "revision"] {
            let mut wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            wire[field] = serde_json::json!(0);
            assert!(AddressBook::decode(&serde_json::to_vec(&wire).unwrap(), [1; 32]).is_err());
        }
        let mut wire: WireStore = serde_json::from_slice(&bytes).unwrap();
        wire.entries[1].address = wire.entries[0].address;
        assert_eq!(
            AddressBook::decode(&serde_json::to_vec(&wire).unwrap(), [1; 32]),
            Err(Error::AddressCollision)
        );
        wire.entries[1].address = Ipv4Addr::new(10, 1, 2, 3);
        assert_eq!(
            AddressBook::decode(&serde_json::to_vec(&wire).unwrap(), [1; 32]),
            Err(Error::InvalidStore)
        );
        assert_eq!(pair().encode().unwrap(), bytes);
    }

    #[test]
    fn insertion_order_does_not_reassign_addresses_or_revival() {
        let first = pair();
        let second = AddressBook::create([1; 32])
            .with_device([3; 32])
            .unwrap()
            .with_device([2; 32])
            .unwrap()
            .with_enabled(true)
            .unwrap();
        assert_eq!(first, second);
        assert_eq!(first.with_device([2; 32]).unwrap(), first);
        let mut exhausted = first.clone();
        exhausted.0.revision = u64::MAX;
        assert_eq!(exhausted.with_enabled(false), Err(Error::RevisionExhausted));
        assert_eq!(exhausted.0.revision, u64::MAX);
    }

    #[test]
    fn actual_hash_collision_refuses_new_binding_including_revoked_history() {
        let mut first = [0; 32];
        first[28..].copy_from_slice(&3004u32.to_be_bytes());
        let mut second = [0; 32];
        second[28..].copy_from_slice(&3719u32.to_be_bytes());
        let book = AddressBook::create([1; 32]).with_device(first).unwrap();
        let before = book.encode().unwrap();
        assert_eq!(
            book.address(first).unwrap(),
            Ipv4Addr::new(100, 119, 114, 15)
        );
        assert_eq!(book.with_device(second), Err(Error::AddressCollision));
        assert_eq!(book.encode().unwrap(), before);
        let revoked = book.with_revoked(first).unwrap();
        let reopened = AddressBook::decode(&revoked.encode().unwrap(), [1; 32]).unwrap();
        assert_eq!(reopened.with_device(second), Err(Error::AddressCollision));
    }

    #[test]
    fn exact_bidirectional_packets_reject_spoof_transit_fragments_and_stale_shape() {
        let book = pair();
        let policy = book.packet_policy([2; 32], [3; 32]).unwrap();
        assert_eq!(policy.revision(), book.revision());
        let mut bytes = vec![0u8; 28];
        bytes[0] = 0x45;
        bytes[2..4].copy_from_slice(&28u16.to_be_bytes());
        bytes[8] = 64;
        bytes[9] = 17;
        bytes[24..26].copy_from_slice(&8u16.to_be_bytes());
        bytes[12..16].copy_from_slice(&policy.local().octets());
        bytes[16..20].copy_from_slice(&policy.remote().octets());
        let mut sum: u32 = bytes[..20]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|word| u32::from(u16::from_be_bytes([word[0], word[1]])))
            .sum();
        while sum >> 16 != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        bytes[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
        assert_eq!(policy.validate(&bytes, false), Ok(()));
        assert_eq!(policy.validate(&bytes, true), Err(Error::Packet));
        let reverse = book.packet_policy([3; 32], [2; 32]).unwrap();
        assert_eq!(reverse.validate(&bytes, true), Ok(()));
        for (index, value) in [(12, 10), (16, 8), (6, 0x20), (0, 0x46), (8, 0), (9, 41)] {
            let mut changed = bytes.clone();
            changed[index] = value;
            assert_eq!(policy.validate(&changed, false), Err(Error::Packet));
        }
        bytes.push(0);
        assert_eq!(policy.validate(&bytes, false), Err(Error::Packet));
        assert_eq!(
            book.with_enabled(false)
                .unwrap()
                .packet_policy([2; 32], [3; 32]),
            Err(Error::Disabled)
        );
    }
}
