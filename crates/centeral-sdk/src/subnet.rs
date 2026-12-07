//! Plain subnet comparison values, not a route lease or local application authority.
//! Provider and native owners must supply current identity and underlay evidence.
use serde::{Deserialize, Deserializer, Serialize};
use std::{net::Ipv4Addr, str::FromStr};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrefixError {
    Invalid,
    ForbiddenSubnet,
    ProtectedOverlap,
}

/// Canonical network address plus prefix length. `/0` is representable as an
/// observation, but `validate_subnet` never accepts it as a subnet permission.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct Ipv4Prefix {
    network: Ipv4Addr,
    length: u8,
}
impl Ipv4Prefix {
    pub fn new(network: Ipv4Addr, length: u8) -> Result<Self, PrefixError> {
        if length > 32 || u32::from(network) & !mask(length) != 0 {
            return Err(PrefixError::Invalid);
        }
        Ok(Self { network, length })
    }
    pub fn network(self) -> Ipv4Addr {
        self.network
    }
    pub fn length(self) -> u8 {
        self.length
    }
    pub fn contains(self, address: Ipv4Addr) -> bool {
        u32::from(address) & mask(self.length) == u32::from(self.network)
    }
    pub fn overlaps(self, other: Self) -> bool {
        self.contains(other.network) || other.contains(self.network)
    }
    /// Protected prefixes are current local-owner observations, never evidence
    /// supplied by an advertisement. A protected host can be represented as /32.
    pub fn validate_subnet(self, protected: &[Self]) -> Result<(), PrefixError> {
        let forbidden = [
            (Ipv4Addr::new(0, 0, 0, 0), 8),
            (Ipv4Addr::new(100, 64, 0, 0), 10),
            (Ipv4Addr::new(127, 0, 0, 0), 8),
            (Ipv4Addr::new(169, 254, 0, 0), 16),
            (Ipv4Addr::new(224, 0, 0, 0), 4),
            (Ipv4Addr::new(240, 0, 0, 0), 4),
        ];
        if self.length == 0
            || forbidden
                .into_iter()
                .any(|(network, length)| self.overlaps(Self { network, length }))
        {
            return Err(PrefixError::ForbiddenSubnet);
        }
        if protected.iter().any(|prefix| self.overlaps(*prefix)) {
            return Err(PrefixError::ProtectedOverlap);
        }
        Ok(())
    }
}
fn mask(length: u8) -> u32 {
    if length == 0 {
        0
    } else {
        u32::MAX << (32 - length)
    }
}
impl FromStr for Ipv4Prefix {
    type Err = PrefixError;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (address, bits) = value.split_once('/').ok_or(PrefixError::Invalid)?;
        let network: Ipv4Addr = address.parse().map_err(|_| PrefixError::Invalid)?;
        let length: u8 = bits.parse().map_err(|_| PrefixError::Invalid)?;
        if network.to_string() != address || length.to_string() != bits {
            return Err(PrefixError::Invalid);
        }
        Self::new(network, length)
    }
}
impl<'de> Deserialize<'de> for Ipv4Prefix {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Wire {
            network: Ipv4Addr,
            length: u8,
        }
        let wire = Wire::deserialize(deserializer)?;
        Self::new(wire.network, wire.length)
            .map_err(|_| serde::de::Error::custom("noncanonical IPv4 prefix"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canonical_boundaries_and_policy_exclusions_are_distinct() {
        for text in [
            "10.0.0.0/8",
            "172.16.0.0/12",
            "192.168.0.0/16",
            "192.168.1.0/24",
            "192.168.1.1/32",
        ] {
            let prefix: Ipv4Prefix = text.parse().unwrap();
            assert_eq!(prefix.validate_subnet(&[]), Ok(()));
        }
        for text in [
            "192.168.1.1/24",
            "10.0.0.0/33",
            "10.0.0.0/08",
            "10.0.0.0/+8",
            " 10.0.0.0/8",
            "10.0.0.0/8/1",
        ] {
            assert_eq!(text.parse::<Ipv4Prefix>(), Err(PrefixError::Invalid));
        }
        for text in [
            "0.0.0.0/0",
            "0.0.0.0/8",
            "100.64.0.0/10",
            "100.0.0.0/8",
            "127.0.0.0/8",
            "169.254.0.0/16",
            "224.0.0.0/4",
            "240.0.0.0/4",
            "128.0.0.0/1",
        ] {
            assert_eq!(
                text.parse::<Ipv4Prefix>().unwrap().validate_subnet(&[]),
                Err(PrefixError::ForbiddenSubnet)
            );
        }
    }
    #[test]
    fn overlap_is_symmetric_and_does_not_include_adjacent_network() {
        let lan: Ipv4Prefix = "192.168.10.0/24".parse().unwrap();
        let host: Ipv4Prefix = "192.168.10.2/32".parse().unwrap();
        assert!(lan.overlaps(host) && host.overlaps(lan));
        assert_eq!(
            lan.validate_subnet(&[host]),
            Err(PrefixError::ProtectedOverlap)
        );
        assert_eq!(
            host.validate_subnet(&[lan]),
            Err(PrefixError::ProtectedOverlap)
        );
        assert!(!lan.overlaps("192.168.11.0/24".parse().unwrap()));
        assert!(lan.contains(Ipv4Addr::new(192, 168, 10, 255)));
        assert!(!lan.contains(Ipv4Addr::new(192, 168, 11, 0)));
    }
    #[test]
    fn deserialization_cannot_create_noncanonical_prefix_or_hidden_fields() {
        for bytes in [
            r#"{"network":"192.168.1.1","length":24}"#,
            r#"{"network":"192.168.1.0","length":33}"#,
            r#"{"network":"192.168.1.0","length":24,"approved":true}"#,
        ] {
            assert!(serde_json::from_str::<Ipv4Prefix>(bytes).is_err());
        }
        let prefix: Ipv4Prefix = "192.168.1.0/24".parse().unwrap();
        assert_eq!(
            serde_json::from_slice::<Ipv4Prefix>(&serde_json::to_vec(&prefix).unwrap()).unwrap(),
            prefix
        );
    }
}
