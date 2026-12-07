//! Subnet-only codec. Owners authenticate every live packet/session separately.
use centeral_sdk::subnet::Ipv4Prefix;
use serde::{Deserialize, Serialize};
use std::{
    net::Ipv4Addr,
    time::{Duration, Instant},
};
pub(super) const APP: &str = "com.centeral.device-subnet-packets";
pub(super) const NAME: &str = "Centeral subnet packets";
pub(super) const PROTOCOL: &str = "centeral.mesh.subnet.ip.v1";
pub(super) const MTU: usize = 1280;
pub(super) const SETUP_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const MAGIC: &[u8; 4] = b"CMSN";
type Result<T> = std::result::Result<T, String>;
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::service::device_mesh) struct Terms {
    pub(in crate::service::device_mesh) account: [u8; 32],
    pub(in crate::service::device_mesh) router: [u8; 32],
    pub(in crate::service::device_mesh) consumer: [u8; 32],
    pub(in crate::service::device_mesh) consumer_address: Ipv4Addr,
    pub(in crate::service::device_mesh) prefix: Ipv4Prefix,
    pub(in crate::service::device_mesh) grant_revision: u64,
    pub(in crate::service::device_mesh) publication_revision: u64,
    pub(in crate::service::device_mesh) expires_at_ms: u64,
}
impl Terms {
    pub(in crate::service::device_mesh) fn validate(&self, protected: &[Ipv4Prefix]) -> Result<()> {
        if self.account == [0; 32]
            || self.router == [0; 32]
            || self.consumer == [0; 32]
            || self.router == self.consumer
            || self.grant_revision == 0
            || self.publication_revision == 0
            || self.expires_at_ms == 0
        {
            return Err("invalid subnet packet identities or revisions".into());
        }
        let octets = self.consumer_address.octets();
        if octets[0] != 100 || !(64..=127).contains(&octets[1]) {
            return Err("subnet consumer address is outside the mesh range".into());
        }
        self.prefix
            .validate_subnet(protected)
            .map_err(|_| "subnet prefix is forbidden or overlaps protected underlay".to_owned())?;
        if self.prefix.contains(self.consumer_address)
            || protected
                .iter()
                .any(|prefix| prefix.contains(self.consumer_address))
        {
            return Err("subnet consumer address overlaps a protected address".into());
        }
        Ok(())
    }
    pub(super) fn validate_live(&self, now_ms: u64, protected: &[Ipv4Prefix]) -> Result<()> {
        self.validate(protected)?;
        if self.expires_at_ms <= now_ms {
            return Err("subnet packet agreement expired".into());
        }
        Ok(())
    }
    fn prefix_host(&self, address: Ipv4Addr) -> bool {
        if !self.prefix.contains(address) {
            return false;
        }
        if self.prefix.length() >= 31 {
            return true;
        }
        let network = u32::from(self.prefix.network());
        let host_mask = u32::MAX >> self.prefix.length();
        let address = u32::from(address);
        address != network && address != (network | host_mask)
    }
    /// Expiry, current underlay, policy and session checks remain owner work.
    pub(super) fn packet(&self, bytes: &[u8], consumer_to_router: bool) -> Result<()> {
        self.validate(&[])?;
        if !(20..=MTU).contains(&bytes.len())
            || bytes[0] != 0x45
            || usize::from(u16::from_be_bytes([bytes[2], bytes[3]])) != bytes.len()
            || u16::from_be_bytes([bytes[6], bytes[7]]) & 0xbfff != 0
            || bytes[8] == 0
            || !matches!(bytes[9], 1 | 6 | 17)
        {
            return Err("unsupported subnet IPv4 packet shape".into());
        }
        // New subnet-only rule. Legacy endpoint filtering stays unchanged.
        let mut sum = bytes[..20]
            .as_chunks::<2>()
            .0
            .iter()
            .fold(0u32, |sum, pair| {
                sum + u32::from(u16::from_be_bytes([pair[0], pair[1]]))
            });
        while sum >> 16 != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        if sum != 0xffff {
            return Err("subnet IPv4 header checksum differs".into());
        }
        let source = Ipv4Addr::new(bytes[12], bytes[13], bytes[14], bytes[15]);
        let destination = Ipv4Addr::new(bytes[16], bytes[17], bytes[18], bytes[19]);
        let allowed = if consumer_to_router {
            source == self.consumer_address && self.prefix_host(destination)
        } else {
            self.prefix_host(source) && destination == self.consumer_address
        };
        if !allowed {
            return Err("subnet IPv4 packet is outside the exact directional grant".into());
        }
        Ok(())
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Agreement {
    pub(super) terms: Terms,
    pub(super) consumer_nonce: [u8; 32],
    pub(super) router_nonce: [u8; 32],
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "phase",
    content = "agreement",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(super) enum Control {
    Offer(Agreement),
    Accept(Agreement),
    Confirm(Agreement),
    Ready(Agreement),
}
impl Control {
    fn agreement(&self) -> &Agreement {
        match self {
            Self::Offer(a) | Self::Accept(a) | Self::Confirm(a) | Self::Ready(a) => a,
        }
    }
    fn validate_shape(&self) -> Result<()> {
        let agreement = self.agreement();
        agreement.terms.validate(&[])?;
        if agreement.consumer_nonce == [0; 32]
            || (matches!(self, Self::Offer(_)) && agreement.router_nonce != [0; 32])
            || (!matches!(self, Self::Offer(_)) && agreement.router_nonce == [0; 32])
        {
            return Err("invalid subnet control nonces".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Offer,
    Accept,
    Confirm,
    ReadyQueued,
    Ready,
}
pub(super) struct Negotiation {
    terms: Terms,
    consumer: bool,
    nonce: [u8; 32],
    deadline: Instant,
    phase: Phase,
    agreement: Option<Agreement>,
}
impl Negotiation {
    pub(super) fn new(terms: Terms, consumer: bool, nonce: [u8; 32], now: Instant) -> Result<Self> {
        terms.validate(&[])?;
        if nonce == [0; 32] {
            return Err("subnet handshake nonce is empty".into());
        }
        let deadline = now
            .checked_add(SETUP_TIMEOUT)
            .ok_or("subnet setup deadline overflow")?;
        Ok(Self {
            terms,
            consumer,
            nonce,
            deadline,
            phase: if consumer {
                Phase::Offer
            } else {
                Phase::Accept
            },
            agreement: None,
        })
    }
    pub(super) fn deadline(&self) -> Instant {
        self.deadline
    }
    fn fresh(&self, now: Instant) -> Result<()> {
        if self.phase != Phase::Ready && now >= self.deadline {
            Err("subnet handshake deadline expired".into())
        } else {
            Ok(())
        }
    }
    pub(super) fn ready(&self) -> Option<&Agreement> {
        if self.phase == Phase::Ready {
            self.agreement.as_ref()
        } else {
            None
        }
    }
    pub(super) fn incoming_agreement(&self) -> Option<&Agreement> {
        if self.phase == Phase::Ready || (!self.consumer && self.phase == Phase::ReadyQueued) {
            self.agreement.as_ref()
        } else {
            None
        }
    }
    pub(super) fn initial(&mut self) -> Option<Control> {
        if !self.consumer || self.phase != Phase::Offer {
            return None;
        }
        let agreement = self.agreement.get_or_insert_with(|| Agreement {
            terms: self.terms.clone(),
            consumer_nonce: self.nonce,
            router_nonce: [0; 32],
        });
        Some(Control::Offer(agreement.clone()))
    }
    pub(super) fn replay(&self) -> Option<Control> {
        let agreement = self.agreement.clone()?;
        match (self.consumer, self.phase) {
            (true, Phase::Offer) => Some(Control::Offer(agreement)),
            (true, Phase::Confirm) => Some(Control::Confirm(agreement)),
            (false, Phase::Confirm) => Some(Control::Accept(agreement)),
            (false, Phase::ReadyQueued) => Some(Control::Ready(agreement)),
            _ => None,
        }
    }
    pub(super) fn receive(&mut self, control: Control, now: Instant) -> Result<Option<Control>> {
        self.fresh(now)?;
        control.validate_shape()?;
        let value = control.agreement();
        if value.terms != self.terms
            || (self.consumer && value.consumer_nonce != self.nonce)
            || (!self.consumer
                && !matches!(&control, Control::Offer(_))
                && value.router_nonce != self.nonce)
        {
            return Err("subnet control differs from the original role or policy terms".into());
        }
        match (self.consumer, self.phase, control) {
            (true, Phase::Offer, Control::Accept(value)) => {
                if self.agreement.is_none() {
                    return Err("subnet Accept preceded the original Offer".into());
                }
                self.agreement = Some(value.clone());
                self.phase = Phase::Confirm;
                Ok(Some(Control::Confirm(value)))
            }
            (true, Phase::Confirm | Phase::Ready, Control::Accept(value)) => {
                if self.agreement.as_ref() != Some(&value) {
                    return Err("subnet Accept replay changed".into());
                }
                Ok(Some(Control::Confirm(value)))
            }
            (true, Phase::Confirm | Phase::Ready, Control::Ready(value)) => {
                if self.agreement.as_ref() != Some(&value) {
                    return Err("subnet Ready differs".into());
                }
                self.phase = Phase::Ready;
                Ok(None)
            }
            (false, Phase::Accept, Control::Offer(mut value)) => {
                value.router_nonce = self.nonce;
                self.agreement = Some(value.clone());
                self.phase = Phase::Confirm;
                Ok(Some(Control::Accept(value)))
            }
            (false, Phase::Confirm | Phase::ReadyQueued | Phase::Ready, Control::Offer(value)) => {
                let expected = self
                    .agreement
                    .as_ref()
                    .ok_or("subnet original Offer is absent")?;
                if value.consumer_nonce != expected.consumer_nonce {
                    return Err("subnet Offer replay changed".into());
                }
                Ok(Some(Control::Accept(expected.clone())))
            }
            (
                false,
                Phase::Confirm | Phase::ReadyQueued | Phase::Ready,
                Control::Confirm(value),
            ) => {
                if self.agreement.as_ref() != Some(&value) {
                    return Err("subnet Confirm differs".into());
                }
                if self.phase == Phase::Confirm {
                    self.phase = Phase::ReadyQueued;
                }
                Ok(Some(Control::Ready(value)))
            }
            _ => Err("subnet control arrived in the wrong role or phase".into()),
        }
    }
    pub(super) fn written(&mut self, control: &Control, now: Instant) -> Result<()> {
        self.fresh(now)?;
        control.validate_shape()?;
        if control.agreement().terms != self.terms {
            return Err("written subnet terms changed".into());
        }
        match control {
            Control::Offer(value)
                if self.consumer
                    && self.agreement.is_some()
                    && value.consumer_nonce == self.nonce =>
            {
                Ok(())
            }
            Control::Accept(value) if !self.consumer && self.agreement.as_ref() == Some(value) => {
                Ok(())
            }
            Control::Confirm(value)
                if self.consumer
                    && self.agreement.as_ref() == Some(value)
                    && matches!(self.phase, Phase::Confirm | Phase::Ready) =>
            {
                Ok(())
            }
            Control::Ready(value)
                if !self.consumer
                    && self.agreement.as_ref() == Some(value)
                    && matches!(self.phase, Phase::ReadyQueued | Phase::Ready) =>
            {
                self.phase = Phase::Ready;
                Ok(())
            }
            _ => Err("written subnet control was not the original local transition".into()),
        }
    }
}

const WIRE_VERSION: u8 = 1;
const HEADER: usize = 10;
const MAX_SESSION: usize = 256;
const MAX_CONTROL: usize = 2048;
const PACKET_NONCES: usize = 64;
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Body<'a> {
    Control(Control),
    Packet {
        first: [u8; 32],
        second: [u8; 32],
        bytes: &'a [u8],
    },
}
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Frame<'a> {
    pub(super) session: &'a str,
    pub(super) body: Body<'a>,
}
pub(super) fn recognized(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC)
}
fn wrap(session: &str, kind: u8, payload: &[u8]) -> Result<Vec<u8>> {
    if session.is_empty() || session.len() > MAX_SESSION {
        return Err("subnet session name exceeds bound or is empty".into());
    }
    let session_len = u16::try_from(session.len()).map_err(|_| "subnet session length overflow")?;
    let payload_len = u16::try_from(payload.len()).map_err(|_| "subnet payload length overflow")?;
    let mut frame = Vec::with_capacity(HEADER + session.len() + payload.len());
    frame.extend_from_slice(MAGIC);
    frame.push(WIRE_VERSION);
    frame.push(kind);
    frame.extend_from_slice(&session_len.to_be_bytes());
    frame.extend_from_slice(&payload_len.to_be_bytes());
    frame.extend_from_slice(session.as_bytes());
    frame.extend_from_slice(payload);
    Ok(frame)
}
pub(super) fn control(session: &str, control: &Control) -> Result<Vec<u8>> {
    control.validate_shape()?;
    let payload = serde_json::to_vec(control).map_err(|error| error.to_string())?;
    if payload.len() > MAX_CONTROL {
        return Err("subnet control exceeds bound".into());
    }
    wrap(session, 0, &payload)
}
pub(super) fn packet(
    session: &str,
    first: [u8; 32],
    second: [u8; 32],
    bytes: &[u8],
) -> Result<Vec<u8>> {
    if first == [0; 32] || second == [0; 32] || !(20..=MTU).contains(&bytes.len()) {
        return Err("subnet packet frame has invalid nonces or length".into());
    }
    let mut payload = Vec::with_capacity(PACKET_NONCES + bytes.len());
    payload.extend_from_slice(&first);
    payload.extend_from_slice(&second);
    payload.extend_from_slice(bytes);
    wrap(session, 1, &payload)
}
pub(super) fn decode(bytes: &[u8]) -> Result<Frame<'_>> {
    if bytes.len() < HEADER || !recognized(bytes) || bytes[4] != WIRE_VERSION {
        return Err("unsupported subnet frame header".into());
    }
    let session_len = usize::from(u16::from_be_bytes([bytes[6], bytes[7]]));
    let payload_len = usize::from(u16::from_be_bytes([bytes[8], bytes[9]]));
    let session_end = HEADER + session_len;
    if session_len == 0 || session_len > MAX_SESSION || bytes.len() != session_end + payload_len {
        return Err("subnet frame lengths differ or exceed bounds".into());
    }
    let session = std::str::from_utf8(&bytes[HEADER..session_end])
        .map_err(|_| "subnet session name is not UTF-8")?;
    let payload = &bytes[session_end..];
    let body = match bytes[5] {
        0 => {
            if payload.len() > MAX_CONTROL {
                return Err("subnet control exceeds bound".into());
            }
            let control: Control =
                serde_json::from_slice(payload).map_err(|error| error.to_string())?;
            control.validate_shape()?;
            Body::Control(control)
        }
        1 => {
            if !(PACKET_NONCES + 20..=PACKET_NONCES + MTU).contains(&payload.len()) {
                return Err("subnet packet frame exceeds bounds".into());
            }
            let mut first = [0; 32];
            let mut second = [0; 32];
            first.copy_from_slice(&payload[..32]);
            second.copy_from_slice(&payload[32..PACKET_NONCES]);
            if first == [0; 32] || second == [0; 32] {
                return Err("subnet packet frame nonce is empty".into());
            }
            Body::Packet {
                first,
                second,
                bytes: &payload[PACKET_NONCES..],
            }
        }
        _ => return Err("unsupported subnet frame kind".into()),
    };
    Ok(Frame { session, body })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn terms() -> Terms {
        Terms {
            account: [1; 32],
            router: [3; 32],
            consumer: [2; 32],
            consumer_address: Ipv4Addr::new(100, 64, 1, 1),
            prefix: Ipv4Prefix::new(Ipv4Addr::new(192, 168, 10, 0), 24).unwrap(),
            grant_revision: 7,
            publication_revision: 11,
            expires_at_ms: 1000,
        }
    }
    fn checksum(bytes: &mut [u8]) {
        bytes[10] = 0;
        bytes[11] = 0;
        let mut sum = bytes[..20]
            .as_chunks::<2>()
            .0
            .iter()
            .fold(0u32, |sum, pair| {
                sum + u32::from(u16::from_be_bytes([pair[0], pair[1]]))
            });
        while sum >> 16 != 0 {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        bytes[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
    }
    fn ipv4(source: Ipv4Addr, destination: Ipv4Addr, protocol: u8, len: usize) -> Vec<u8> {
        let mut bytes = vec![0; len];
        bytes[0] = 0x45;
        bytes[2..4].copy_from_slice(&(len as u16).to_be_bytes());
        bytes[8] = 64;
        bytes[9] = protocol;
        bytes[12..16].copy_from_slice(&source.octets());
        bytes[16..20].copy_from_slice(&destination.octets());
        checksum(&mut bytes);
        bytes
    }
    fn peers(now: Instant) -> (Negotiation, Negotiation) {
        (
            Negotiation::new(terms(), true, [4; 32], now).unwrap(),
            Negotiation::new(terms(), false, [5; 32], now).unwrap(),
        )
    }
    #[test]
    fn ready_requires_the_router_ready_write_and_exact_replays_preserve_it() {
        let now = Instant::now();
        let (mut consumer, mut router) = peers(now);
        assert_eq!(consumer.deadline(), now + SETUP_TIMEOUT);
        assert!(router.initial().is_none());
        assert!(consumer.ready().is_none());
        let offer = consumer.initial().unwrap();
        consumer.written(&offer, now).unwrap();
        assert_eq!(consumer.replay(), Some(offer.clone()));
        let accept = router.receive(offer.clone(), now).unwrap().unwrap();
        assert_eq!(router.replay(), Some(accept.clone()));
        router.written(&accept, now).unwrap();
        let confirm = consumer.receive(accept.clone(), now).unwrap().unwrap();
        assert_eq!(consumer.replay(), Some(confirm.clone()));
        consumer.written(&confirm, now).unwrap();
        let ready = router.receive(confirm.clone(), now).unwrap().unwrap();
        assert!(router.ready().is_none());
        assert_eq!(router.incoming_agreement(), Some(ready.agreement()));
        assert_eq!(router.replay(), Some(ready.clone()));
        assert!(consumer.receive(ready.clone(), now).unwrap().is_none());
        assert!(consumer.ready().is_some());
        assert!(router.ready().is_none());
        router.written(&ready, now).unwrap();
        assert_eq!(consumer.ready(), router.ready());
        let later = now + SETUP_TIMEOUT + Duration::from_secs(1);
        assert_eq!(router.receive(offer, later).unwrap(), Some(accept.clone()));
        assert_eq!(
            consumer.receive(accept, later).unwrap(),
            Some(confirm.clone())
        );
        assert_eq!(router.receive(confirm, later).unwrap(), Some(ready.clone()));
        router.written(&ready, later).unwrap();
        consumer.receive(ready.clone(), later).unwrap();
        let mut wrong = ready.agreement().clone();
        wrong.router_nonce = [6; 32];
        assert!(consumer.receive(Control::Ready(wrong), later).is_err());
        assert_eq!(consumer.ready(), router.ready());
    }
    #[test]
    fn handshake_rejects_wrong_roles_changed_terms_and_late_uncommitted_ready() {
        let now = Instant::now();
        let (mut consumer, mut router) = peers(now);
        let offer = consumer.initial().unwrap();
        assert!(consumer.receive(offer.clone(), now).is_err());
        let accept = router.receive(offer.clone(), now).unwrap().unwrap();
        assert!(router.receive(accept.clone(), now).is_err());
        let expected = accept.agreement().clone();
        let mut changes = Vec::new();
        let mut value = expected.clone();
        value.terms.account = [8; 32];
        changes.push(value);
        let mut value = expected.clone();
        value.terms.router = [8; 32];
        changes.push(value);
        let mut value = expected.clone();
        value.terms.consumer = [8; 32];
        changes.push(value);
        let mut value = expected.clone();
        value.terms.consumer_address = Ipv4Addr::new(100, 64, 1, 2);
        changes.push(value);
        let mut value = expected.clone();
        value.terms.grant_revision += 1;
        changes.push(value);
        let mut value = expected.clone();
        value.terms.publication_revision += 1;
        changes.push(value);
        let mut value = expected.clone();
        value.terms.expires_at_ms += 1;
        changes.push(value);
        let mut value = expected.clone();
        value.terms.prefix = Ipv4Prefix::new(Ipv4Addr::new(192, 168, 11, 0), 24).unwrap();
        changes.push(value);
        let mut value = expected.clone();
        value.consumer_nonce = [8; 32];
        changes.push(value);
        for value in changes {
            assert!(consumer.receive(Control::Accept(value), now).is_err());
        }
        assert_eq!(consumer.replay(), Some(offer));
        let confirm = consumer.receive(accept, now).unwrap().unwrap();
        let ready = router.receive(confirm, now).unwrap().unwrap();
        assert!(router.written(&ready, now + SETUP_TIMEOUT).is_err());
        assert!(router.ready().is_none());
        assert!(consumer.receive(ready, now + SETUP_TIMEOUT).is_err());
        assert!(consumer.ready().is_none());
        assert!(terms().validate_live(999, &[]).is_ok());
        assert!(terms().validate_live(1000, &[]).is_err());
        assert!(Negotiation::new(terms(), true, [0; 32], now).is_err());
    }

    #[test]
    fn directional_packets_cannot_escape_the_exact_grant_or_use_network_broadcast() {
        let value = terms();
        let host = Ipv4Addr::new(192, 168, 10, 42);
        for protocol in [1, 6, 17] {
            let outbound = ipv4(value.consumer_address, host, protocol, 40);
            let inbound = ipv4(host, value.consumer_address, protocol, 40);
            value.packet(&outbound, true).unwrap();
            value.packet(&inbound, false).unwrap();
            assert!(value.packet(&outbound, false).is_err());
            assert!(value.packet(&inbound, true).is_err());
        }
        for destination in [
            Ipv4Addr::new(192, 168, 10, 0),
            Ipv4Addr::new(192, 168, 10, 255),
            Ipv4Addr::new(192, 168, 11, 42),
            Ipv4Addr::new(100, 64, 1, 2),
        ] {
            assert!(
                value
                    .packet(&ipv4(value.consumer_address, destination, 17, 28), true)
                    .is_err()
            );
            assert!(
                value
                    .packet(&ipv4(destination, value.consumer_address, 17, 28), false)
                    .is_err()
            );
        }
        assert!(
            value
                .packet(&ipv4(Ipv4Addr::new(100, 64, 1, 2), host, 17, 28), true)
                .is_err()
        );
        assert!(
            value
                .packet(&ipv4(host, Ipv4Addr::new(100, 64, 1, 2), 17, 28), false)
                .is_err()
        );
        for length in [31, 32] {
            let mut small = value.clone();
            small.prefix = Ipv4Prefix::new(Ipv4Addr::new(192, 168, 10, 0), length).unwrap();
            small
                .packet(
                    &ipv4(small.consumer_address, small.prefix.network(), 17, 28),
                    true,
                )
                .unwrap();
            small
                .packet(
                    &ipv4(small.prefix.network(), small.consumer_address, 17, 28),
                    false,
                )
                .unwrap();
            let last = if length == 31 {
                Ipv4Addr::new(192, 168, 10, 1)
            } else {
                small.prefix.network()
            };
            small
                .packet(&ipv4(small.consumer_address, last, 17, 28), true)
                .unwrap();
            assert!(
                small
                    .packet(
                        &ipv4(
                            small.consumer_address,
                            Ipv4Addr::new(192, 168, 10, 2),
                            17,
                            28
                        ),
                        true
                    )
                    .is_err()
            );
        }
        let protected = Ipv4Prefix::new(host, 32).unwrap();
        assert!(value.validate_live(0, &[protected]).is_err());
        let consumer_protected = Ipv4Prefix::new(value.consumer_address, 32).unwrap();
        assert!(value.validate_live(0, &[consumer_protected]).is_err());
        for (network, length) in [
            (Ipv4Addr::UNSPECIFIED, 0),
            (Ipv4Addr::new(100, 64, 0, 0), 10),
            (Ipv4Addr::new(127, 0, 0, 0), 8),
            (Ipv4Addr::new(169, 254, 0, 0), 16),
        ] {
            let mut forbidden = value.clone();
            forbidden.prefix = Ipv4Prefix::new(network, length).unwrap();
            assert!(forbidden.validate(&[]).is_err());
        }
        let mut invalid = value.clone();
        invalid.consumer_address = Ipv4Addr::new(100, 128, 0, 1);
        assert!(invalid.validate(&[]).is_err());
        let mut invalid = value.clone();
        invalid.consumer = invalid.router;
        assert!(invalid.validate(&[]).is_err());
        let mut invalid = value.clone();
        invalid.account = [0; 32];
        assert!(invalid.validate(&[]).is_err());
        let mut invalid = value.clone();
        invalid.grant_revision = 0;
        assert!(invalid.validate(&[]).is_err());
        let mut invalid = value;
        invalid.publication_revision = 0;
        assert!(invalid.validate(&[]).is_err());
    }
    #[test]
    fn subnet_header_checksum_and_unfragmented_ipv4_bounds_are_enforced() {
        let value = terms();
        let host = Ipv4Addr::new(192, 168, 10, 42);
        let original = ipv4(value.consumer_address, host, 17, 28);
        let mut broken = original.clone();
        broken[10] ^= 1;
        assert!(
            value
                .packet(&broken, true)
                .unwrap_err()
                .contains("checksum")
        );
        for (index, byte) in [(0, 0x65), (0, 0x46), (8, 0), (9, 47)] {
            let mut broken = original.clone();
            broken[index] = byte;
            checksum(&mut broken);
            assert!(value.packet(&broken, true).is_err());
        }
        for fragment in [0x8000u16, 0x2000, 1, 0x4001] {
            let mut broken = original.clone();
            broken[6..8].copy_from_slice(&fragment.to_be_bytes());
            checksum(&mut broken);
            assert!(value.packet(&broken, true).is_err());
        }
        let mut df = original.clone();
        df[6..8].copy_from_slice(&0x4000u16.to_be_bytes());
        checksum(&mut df);
        value.packet(&df, true).unwrap();
        let mut wrong_length = original.clone();
        wrong_length[2..4].copy_from_slice(&27u16.to_be_bytes());
        checksum(&mut wrong_length);
        assert!(value.packet(&wrong_length, true).is_err());
        for length in 0..20 {
            assert!(value.packet(&original[..length], true).is_err());
        }
        value
            .packet(&ipv4(value.consumer_address, host, 17, MTU), true)
            .unwrap();
        assert!(
            value
                .packet(&ipv4(value.consumer_address, host, 17, MTU + 1), true)
                .is_err()
        );
    }

    #[test]
    fn subnet_wire_is_separate_bounded_exact_and_round_trips_owned_agreements() {
        let now = Instant::now();
        let (mut consumer, mut router) = peers(now);
        let offer = consumer.initial().unwrap();
        let accept = router.receive(offer.clone(), now).unwrap().unwrap();
        let confirm = consumer.receive(accept.clone(), now).unwrap().unwrap();
        let ready = router.receive(confirm.clone(), now).unwrap().unwrap();
        for value in [offer.clone(), accept, confirm, ready] {
            let encoded = control("owned-session", &value).unwrap();
            assert!(recognized(&encoded));
            assert_eq!(
                decode(&encoded).unwrap(),
                Frame {
                    session: "owned-session",
                    body: Body::Control(value)
                }
            );
            for length in 0..encoded.len() {
                assert!(decode(&encoded[..length]).is_err());
            }
            let mut trailing = encoded.clone();
            trailing.push(0);
            assert!(decode(&trailing).is_err());
            for (index, byte) in [(0, b'E'), (4, 2), (5, 2), (HEADER, 0xff)] {
                let mut invalid = encoded.clone();
                invalid[index] = byte;
                assert!(decode(&invalid).is_err());
            }
        }
        assert!(!recognized(b"CMSH\x01\x00"));
        assert!(!recognized(b"CMS"));
        assert!(control("", &offer).is_err());
        assert!(control(&"s".repeat(MAX_SESSION + 1), &offer).is_err());
        let session = "s".repeat(MAX_SESSION);
        let max_session = control(&session, &offer).unwrap();
        assert_eq!(decode(&max_session).unwrap().session, session);
        let bytes = ipv4(
            terms().consumer_address,
            Ipv4Addr::new(192, 168, 10, 42),
            17,
            MTU,
        );
        let encoded = packet("owned-session", [4; 32], [5; 32], &bytes).unwrap();
        assert_eq!(
            decode(&encoded).unwrap(),
            Frame {
                session: "owned-session",
                body: Body::Packet {
                    first: [4; 32],
                    second: [5; 32],
                    bytes: &bytes
                }
            }
        );
        assert!(packet("owned-session", [0; 32], [5; 32], &bytes).is_err());
        assert!(packet("owned-session", [4; 32], [0; 32], &bytes).is_err());
        assert!(packet("owned-session", [4; 32], [5; 32], &bytes[..19]).is_err());
        assert!(packet("owned-session", [4; 32], [5; 32], &vec![0; MTU + 1]).is_err());
        let mut empty_first = encoded.clone();
        let start = HEADER + "owned-session".len();
        empty_first[start..start + 32].fill(0);
        assert!(decode(&empty_first).is_err());
        let oversized = wrap("owned-session", 1, &vec![1; PACKET_NONCES + MTU + 1]).unwrap();
        assert!(decode(&oversized).is_err());
        let oversized = wrap("owned-session", 0, &vec![b' '; MAX_CONTROL + 1]).unwrap();
        assert!(decode(&oversized).is_err());
    }
    #[test]
    fn decoded_control_cannot_bypass_canonical_terms_or_nonce_validation() {
        let mut consumer = Negotiation::new(terms(), true, [4; 32], Instant::now()).unwrap();
        let offer = consumer.initial().unwrap();
        let original = serde_json::to_value(&offer).unwrap();
        let mut unknown = original.clone();
        unknown["extra"] = serde_json::json!(true);
        let mut unknown_terms = original.clone();
        unknown_terms["agreement"]["terms"]["extra"] = serde_json::json!(true);
        let mut unknown_agreement = original.clone();
        unknown_agreement["agreement"]["extra"] = serde_json::json!(true);
        for changed in [unknown, unknown_terms, unknown_agreement] {
            let bytes = wrap("owned-session", 0, &serde_json::to_vec(&changed).unwrap()).unwrap();
            assert!(decode(&bytes).is_err());
        }
        let mut invalid = offer.agreement().clone();
        invalid.consumer_nonce = [0; 32];
        let mut invalid_router = offer.agreement().clone();
        invalid_router.router_nonce = [5; 32];
        let mut invalid_account = offer.agreement().clone();
        invalid_account.terms.account = [0; 32];
        let mut invalid_revision = offer.agreement().clone();
        invalid_revision.terms.publication_revision = 0;
        for agreement in [invalid, invalid_router, invalid_account, invalid_revision] {
            let changed = Control::Offer(agreement);
            assert!(control("owned-session", &changed).is_err());
            let bytes = wrap("owned-session", 0, &serde_json::to_vec(&changed).unwrap()).unwrap();
            assert!(decode(&bytes).is_err());
        }
        let accept_without_router = Control::Accept(offer.agreement().clone());
        let bytes = wrap(
            "owned-session",
            0,
            &serde_json::to_vec(&accept_without_router).unwrap(),
        )
        .unwrap();
        assert!(decode(&bytes).is_err());
    }
}
