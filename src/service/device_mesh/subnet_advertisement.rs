//! Versioned comparison payload carried by the existing Provider Message path.
//! Decoding never authenticates a router or grants access. The original owner
//! must derive peer/account/generation from the actual incoming network event.
use centeral_sdk::subnet::Ipv4Prefix;
use serde::{Deserialize, Serialize};

pub(super) const APP: &str = "com.centeral.device-subnets";
pub(super) const NAME: &str = "Centeral subnet policies";
pub(super) const PROTOCOL: &str = "centeral.mesh.subnet-advertisement.v1";
const MAX_BYTES: usize = 8192;
pub(super) const MAX_PREFIXES: usize = 64;
const MAX_VALIDITY_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::service::device_mesh) enum Error {
    Invalid,
    Expired,
    TooLarge,
}
type Result<T> = std::result::Result<T, Error>;
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    version: u8,
    revision: u64,
    expires_at_ms: u64,
    prefixes: Vec<Ipv4Prefix>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::service::device_mesh) struct Publication(Wire);
impl Publication {
    pub(in crate::service::device_mesh) fn advertise(
        revision: u64,
        expires_at_ms: u64,
        mut prefixes: Vec<Ipv4Prefix>,
        now_ms: u64,
    ) -> Result<Self> {
        if prefixes.is_empty() {
            return Err(Error::Invalid);
        }
        prefixes.sort_unstable();
        let value = Self(Wire {
            version: 1,
            revision,
            expires_at_ms,
            prefixes,
        });
        value.eligible_at(now_ms)?;
        Ok(value)
    }
    pub(in crate::service::device_mesh) fn withdraw(revision: u64) -> Result<Self> {
        let value = Self(Wire {
            version: 1,
            revision,
            expires_at_ms: 0,
            prefixes: Vec::new(),
        });
        value.validate_shape()?;
        Ok(value)
    }
    pub(in crate::service::device_mesh) fn revision(&self) -> u64 {
        self.0.revision
    }
    pub(in crate::service::device_mesh) fn expires_at_ms(&self) -> u64 {
        self.0.expires_at_ms
    }
    pub(in crate::service::device_mesh) fn prefixes(&self) -> &[Ipv4Prefix] {
        &self.0.prefixes
    }
    pub(in crate::service::device_mesh) fn withdrawn(&self) -> bool {
        self.0.prefixes.is_empty()
    }
    fn validate_shape(&self) -> Result<()> {
        if self.0.version != 1 || self.0.revision == 0 {
            return Err(Error::Invalid);
        }
        if self.0.prefixes.len() > MAX_PREFIXES {
            return Err(Error::TooLarge);
        }
        if self.withdrawn() {
            return if self.0.expires_at_ms == 0 {
                Ok(())
            } else {
                Err(Error::Invalid)
            };
        }
        if self.0.expires_at_ms == 0 {
            return Err(Error::Invalid);
        }
        for (index, prefix) in self.0.prefixes.iter().enumerate() {
            prefix.validate_subnet(&[]).map_err(|_| Error::Invalid)?;
            if index > 0 && self.0.prefixes[index - 1] >= *prefix {
                return Err(Error::Invalid);
            }
            if self.0.prefixes[..index]
                .iter()
                .any(|previous| previous.overlaps(*prefix))
            {
                return Err(Error::Invalid);
            }
        }
        Ok(())
    }
    /// Structural decoding preserves expired high-water/tombstone evidence.
    /// The owner must invalidate older selections on a newer authenticated
    /// revision before considering whether this publication can be live.
    pub(in crate::service::device_mesh) fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_BYTES {
            return Err(Error::TooLarge);
        }
        let value = Self(serde_json::from_slice(bytes).map_err(|_| Error::Invalid)?);
        value.validate_shape()?;
        Ok(value)
    }
    pub(in crate::service::device_mesh) fn encode(&self) -> Result<Vec<u8>> {
        self.validate_shape()?;
        let bytes = serde_json::to_vec(&self.0).map_err(|_| Error::Invalid)?;
        if bytes.len() > MAX_BYTES {
            return Err(Error::TooLarge);
        }
        Ok(bytes)
    }
    /// Eligibility is separate from parsing and never authenticates a sender.
    /// Withdrawal is intentionally ineligible even though it remains decodable.
    pub(in crate::service::device_mesh) fn eligible_at(&self, now_ms: u64) -> Result<()> {
        self.validate_shape()?;
        let validity = self
            .0
            .expires_at_ms
            .checked_sub(now_ms)
            .ok_or(Error::Expired)?;
        if self.withdrawn() || validity == 0 {
            return Err(Error::Expired);
        }
        if validity > MAX_VALIDITY_MS {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn prefix(value: &str) -> Ipv4Prefix {
        value.parse().unwrap()
    }
    #[test]
    fn only_bounded_canonical_snapshots_decode_and_identity_is_not_payload_authority() {
        let value = Publication::advertise(
            7,
            2000,
            vec![prefix("192.168.2.0/24"), prefix("192.168.1.0/24")],
            1000,
        )
        .unwrap();
        let bytes = value.encode().unwrap();
        assert_eq!(Publication::decode(&bytes).unwrap(), value);
        assert_eq!(value.revision(), 7);
        assert_eq!(value.expires_at_ms(), 2000);
        assert_eq!(
            value.prefixes(),
            &[prefix("192.168.1.0/24"), prefix("192.168.2.0/24")]
        );
        for field in ["router", "account", "authenticated", "selected"] {
            let mut wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            wire[field] = serde_json::json!(true);
            assert_eq!(
                Publication::decode(&serde_json::to_vec(&wire).unwrap()),
                Err(Error::Invalid)
            );
        }
        let mut wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        wire["prefixes"][0]["network"] = serde_json::json!("192.168.1.1");
        assert_eq!(
            Publication::decode(&serde_json::to_vec(&wire).unwrap()),
            Err(Error::Invalid)
        );
        let mut wire: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        wire["version"] = serde_json::json!(2);
        assert_eq!(
            Publication::decode(&serde_json::to_vec(&wire).unwrap()),
            Err(Error::Invalid)
        );
        assert_eq!(
            Publication::decode(&vec![b' '; MAX_BYTES + 1]),
            Err(Error::TooLarge)
        );
    }
    #[test]
    fn expiry_is_bounded_and_withdrawal_remains_an_explicit_tombstone() {
        assert_eq!(
            Publication::advertise(1, 1000, vec![prefix("192.168.1.0/24")], 1000),
            Err(Error::Expired)
        );
        assert_eq!(
            Publication::advertise(1, u64::MAX, vec![prefix("192.168.1.0/24")], 1000),
            Err(Error::Invalid)
        );
        let active = Publication::advertise(1, 1001, vec![prefix("192.168.1.0/24")], 1000).unwrap();
        assert_eq!(
            Publication::decode(&active.encode().unwrap())
                .unwrap()
                .eligible_at(1001),
            Err(Error::Expired)
        );
        let withdrawn = Publication::withdraw(2).unwrap();
        assert!(withdrawn.withdrawn());
        assert_eq!(
            Publication::decode(&withdrawn.encode().unwrap()).unwrap(),
            withdrawn
        );
        assert_eq!(Publication::withdraw(0), Err(Error::Invalid));
        assert_eq!(withdrawn.eligible_at(0), Err(Error::Expired));
        // A newer already-expired claim still reaches the owner as revision
        // evidence; rejecting it in parsing would leave an older lease live.
        let previous = Publication::advertise(1, 100, vec![prefix("192.168.1.0/24")], 1).unwrap();
        let newer = Publication::advertise(2, 50, vec![prefix("192.168.1.0/24")], 1).unwrap();
        let received = Publication::decode(&newer.encode().unwrap()).unwrap();
        assert!(received.revision() > previous.revision());
        assert_eq!(previous.eligible_at(60), Ok(()));
        assert_eq!(received.eligible_at(60), Err(Error::Expired));
        assert_eq!(
            Publication::advertise(1, 1001, Vec::new(), 1000),
            Err(Error::Invalid)
        );
    }
    #[test]
    fn overlapping_duplicate_and_forbidden_announcements_are_rejected() {
        for prefixes in [
            vec![prefix("192.168.1.0/24"), prefix("192.168.1.0/24")],
            vec![prefix("192.168.1.0/24"), prefix("192.168.1.128/25")],
            vec![prefix("100.64.0.0/10")],
            vec![prefix("0.0.0.0/0")],
        ] {
            assert_eq!(
                Publication::advertise(1, 1001, prefixes, 1000),
                Err(Error::Invalid)
            );
        }
        assert_eq!(
            Publication::advertise(
                1,
                1001,
                vec![prefix("192.168.1.0/24"); MAX_PREFIXES + 1],
                1000
            ),
            Err(Error::TooLarge)
        );
    }
}
