#![forbid(unsafe_code)]

use crate::backend::{Capabilities, ControlCapabilities, Description, VideoFormat};
use crate::controller_route::{ProviderRouteSignal, SelectedRoute};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

pub const PROTOCOL: &str = "centeral.desktop.v1";
pub const MAX_SIGNAL_BYTES: usize = 64 * 1024;
const MAX_SDP_BYTES: usize = 48 * 1024;
const MAX_PENDING: usize = 32;
const MAX_RESPONDERS: usize = 64;
const FRESH_FOR: Duration = Duration::from_secs(30);

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub version: u8,
    pub from_instance: String,
    pub to_instance: Option<String>,
    pub device_id: String,
    pub body: Signal,
}

impl std::fmt::Debug for Envelope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Envelope")
            .field("version", &self.version)
            .field("addressed", &self.to_instance.is_some())
            .field("body", &self.body)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Signal {
    Discover {
        nonce: String,
    },
    Available {
        nonce: String,
        capabilities: Capabilities,
        name: String,
    },
    Probe {
        id: String,
        generation: u64,
        want_control: bool,
        sharing: bool,
        #[serde(default)]
        route: SelectedRoute,
    },
    Challenge {
        id: String,
        nonce: String,
    },
    Confirm {
        id: String,
        nonce: String,
    },
    Accepted {
        id: String,
        allow_control: bool,
    },
    Offer {
        id: String,
        description: Description,
        format: VideoFormat,
        control_permitted: bool,
        control_capabilities: ControlCapabilities,
    },
    Answer {
        id: String,
        description: Description,
    },
    Declined {
        id: String,
    },
    Stop {
        id: String,
    },
    ProviderRoute {
        signal: ProviderRouteSignal,
    },
}

impl std::fmt::Debug for Signal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Discover { .. } => "Discover { .. }",
            Self::Available { .. } => "Available { .. }",
            Self::Probe { .. } => "Probe { .. }",
            Self::Challenge { .. } => "Challenge { .. }",
            Self::Confirm { .. } => "Confirm { .. }",
            Self::Accepted { .. } => "Accepted { .. }",
            Self::Offer { .. } => "Offer { .. }",
            Self::Answer { .. } => "Answer { .. }",
            Self::Declined { .. } => "Declined { .. }",
            Self::Stop { .. } => "Stop { .. }",
            Self::ProviderRoute { .. } => "ProviderRoute { .. }",
        })
    }
}

pub fn fresh_nonce() -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let bytes = rand::random::<[u8; 32]>();
    let mut result = String::with_capacity(64);
    for byte in bytes {
        result.push(char::from(HEX[usize::from(byte >> 4)]));
        result.push(char::from(HEX[usize::from(byte & 15)]));
    }
    result
}

pub fn fresh_generation() -> u64 {
    loop {
        let generation = rand::random::<u64>();
        if generation != 0 {
            return generation;
        }
    }
}

fn nonce_valid(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn label_valid(value: &str, limit: usize, empty: bool) -> bool {
    (empty || !value.is_empty()) && value.len() <= limit && !value.chars().any(char::is_control)
}

fn description_valid(description: &Description) -> bool {
    !description.sdp.is_empty()
        && description.sdp.len() <= MAX_SDP_BYTES
        && !description.sdp.as_bytes().contains(&0)
        && !description.candidates.is_empty()
        && description.candidates.len() <= 16
        && description.candidates.iter().all(|candidate| {
            candidate.port() != 0
                && !candidate.ip().is_unspecified()
                && !candidate.ip().is_multicast()
        })
}

impl Envelope {
    pub fn validate(&self) -> Result<(), String> {
        if self.version != 1
            || !nonce_valid(&self.from_instance)
            || !label_valid(&self.device_id, 128, false)
            || self
                .to_instance
                .as_deref()
                .is_some_and(|value| !nonce_valid(value))
        {
            return Err("Unsupported desktop signaling envelope".into());
        }
        // Only discovery is broadcast. Every negotiation step names the live
        // destination workspace instance before any picker or media work starts.
        if !matches!(self.body, Signal::Discover { .. }) && self.to_instance.is_none() {
            return Err("Desktop signaling destination is missing".into());
        }
        let valid = match &self.body {
            Signal::Discover { nonce } => nonce_valid(nonce),
            Signal::Available {
                nonce,
                capabilities,
                name,
            } => {
                nonce_valid(nonce)
                    && label_valid(name, 256, true)
                    && capabilities
                        .unavailable_reason
                        .as_deref()
                        .is_none_or(|reason| label_valid(reason, 512, true))
            }
            Signal::Probe { id, generation, .. } => nonce_valid(id) && *generation != 0,
            Signal::Challenge { id, nonce } | Signal::Confirm { id, nonce } => {
                nonce_valid(id) && nonce_valid(nonce)
            }
            Signal::Accepted { id, .. } | Signal::Declined { id } | Signal::Stop { id } => {
                nonce_valid(id)
            }
            Signal::Offer {
                id,
                description,
                format,
                ..
            } => nonce_valid(id) && description_valid(description) && format.validate().is_ok(),
            Signal::Answer { id, description } => nonce_valid(id) && description_valid(description),
            Signal::ProviderRoute { signal } => signal.validate(),
        };
        if !valid {
            return Err("Desktop signaling fields are invalid".into());
        }
        Ok(())
    }
}

pub fn encode(envelope: &Envelope) -> Result<Vec<u8>, String> {
    envelope.validate()?;
    let encoded = serde_json::to_vec(envelope)
        .map_err(|_| "Desktop signaling could not be encoded".to_owned())?;
    if encoded.len() > MAX_SIGNAL_BYTES {
        return Err("Desktop signaling exceeds the message limit".into());
    }
    Ok(encoded)
}

pub fn decode(bytes: &[u8]) -> Result<Envelope, String> {
    if bytes.is_empty() || bytes.len() > MAX_SIGNAL_BYTES {
        return Err("Desktop signaling exceeds the message limit".into());
    }
    let envelope: Envelope = serde_json::from_slice(bytes)
        .map_err(|_| "Desktop signaling could not be decoded".to_owned())?;
    envelope.validate()?;
    Ok(envelope)
}

/// The account is taken from SDK Event::Message.from, never from JSON.
/// The device identifier is an account-authenticated routing claim; the provider
/// validates the account/device relationship when routing the reply.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ReplyBinding {
    pub account: String,
    pub device_id: String,
    pub instance: String,
}

impl ReplyBinding {
    fn valid(&self) -> bool {
        nonce_valid(&self.account)
            && label_valid(&self.device_id, 128, false)
            && nonce_valid(&self.instance)
    }
}

struct Discovery {
    account: String,
    device: Option<String>,
    started: Instant,
    responders: BTreeSet<ReplyBinding>,
}

#[derive(Default)]
pub struct DiscoveryTracker {
    pending: BTreeMap<String, Discovery>,
}

impl DiscoveryTracker {
    pub fn record(
        &mut self,
        nonce: String,
        account: String,
        device: Option<String>,
        now: Instant,
    ) -> Result<(), String> {
        self.prune(now);
        if !nonce_valid(&nonce)
            || !nonce_valid(&account)
            || device
                .as_deref()
                .is_some_and(|value| !label_valid(value, 128, false))
        {
            return Err("Desktop discovery binding is invalid".into());
        }
        if self.pending.len() >= MAX_PENDING || self.pending.contains_key(&nonce) {
            return Err("Desktop discovery is already pending".into());
        }
        self.pending.insert(
            nonce,
            Discovery {
                account: account.to_ascii_lowercase(),
                device,
                started: now,
                responders: BTreeSet::new(),
            },
        );
        Ok(())
    }

    pub fn accept(&mut self, authenticated_from: &str, envelope: &Envelope, now: Instant) -> bool {
        self.prune(now);
        if envelope.validate().is_err() {
            return false;
        }
        let Signal::Available { nonce, .. } = &envelope.body else {
            return false;
        };
        let Some(pending) = self.pending.get_mut(nonce) else {
            return false;
        };
        if !pending.account.eq_ignore_ascii_case(authenticated_from)
            || pending
                .device
                .as_deref()
                .is_some_and(|device| device != envelope.device_id)
            || pending.responders.len() >= MAX_RESPONDERS
        {
            return false;
        }
        pending.responders.insert(ReplyBinding {
            account: authenticated_from.to_ascii_lowercase(),
            device_id: envelope.device_id.clone(),
            instance: envelope.from_instance.clone(),
        })
    }

    pub fn prune(&mut self, now: Instant) {
        self.pending.retain(|_, pending| {
            now.checked_duration_since(pending.started)
                .is_some_and(|age| age < FRESH_FOR)
        });
    }
}

struct Challenge {
    binding: ReplyBinding,
    nonce: String,
    started: Instant,
}

#[derive(Default)]
pub struct ChallengeTracker {
    pending: BTreeMap<String, Challenge>,
}

impl ChallengeTracker {
    pub fn issue(
        &mut self,
        id: String,
        mut binding: ReplyBinding,
        now: Instant,
    ) -> Result<String, String> {
        self.prune(now);
        if !nonce_valid(&id) || !binding.valid() {
            return Err("Desktop invitation binding is invalid".into());
        }
        if self.pending.len() >= MAX_PENDING || self.pending.contains_key(&id) {
            return Err("Desktop invitation is already pending".into());
        }
        binding.account.make_ascii_lowercase();
        let nonce = fresh_nonce();
        self.pending.insert(
            id,
            Challenge {
                binding,
                nonce: nonce.clone(),
                started: now,
            },
        );
        Ok(nonce)
    }

    pub fn confirm(&mut self, id: &str, nonce: &str, binding: &ReplyBinding, now: Instant) -> bool {
        self.prune(now);
        let matched = self.pending.get(id).is_some_and(|pending| {
            pending.nonce == nonce
                && pending
                    .binding
                    .account
                    .eq_ignore_ascii_case(&binding.account)
                && pending.binding.device_id == binding.device_id
                && pending.binding.instance == binding.instance
        });
        if matched {
            self.pending.remove(id);
        }
        matched
    }

    pub fn remove(&mut self, id: &str) {
        self.pending.remove(id);
    }

    pub fn prune(&mut self, now: Instant) {
        self.pending.retain(|_, pending| {
            now.checked_duration_since(pending.started)
                .is_some_and(|age| age < FRESH_FOR)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(byte: char) -> String {
        std::iter::repeat_n(byte, 64).collect()
    }

    fn available(nonce: &str) -> Envelope {
        Envelope {
            version: 1,
            from_instance: token('b'),
            to_instance: Some(token('c')),
            device_id: "laptop".into(),
            body: Signal::Available {
                nonce: nonce.into(),
                capabilities: Capabilities::default(),
                name: "Laptop".into(),
            },
        }
    }

    #[test]
    fn wire_round_trip_preserves_bound_destination() {
        let envelope = available(&token('a'));
        let decoded = decode(&encode(&envelope).unwrap()).unwrap();
        assert_eq!(decoded.to_instance, envelope.to_instance);
        assert_eq!(decoded.device_id, envelope.device_id);
        assert!(matches!(decoded.body, Signal::Available { .. }));
    }

    #[test]
    fn message_and_destination_limits_reject_invalid_input() {
        assert!(decode(&vec![b' '; MAX_SIGNAL_BYTES + 1]).is_err());
        let mut envelope = available(&token('a'));
        envelope.to_instance = None;
        assert!(encode(&envelope).is_err());
        envelope.to_instance = Some(token('c'));
        envelope.device_id = "bad\nname".into();
        assert!(encode(&envelope).is_err());
    }

    #[test]
    fn offer_uses_the_portable_video_envelope_in_both_orientations() {
        let mut envelope = available(&token('a'));
        envelope.body = Signal::Offer {
            id: token('d'),
            description: Description {
                sdp: "v=0\r\n".into(),
                candidates: vec!["127.0.0.1:9000".parse().unwrap()],
            },
            format: VideoFormat {
                width: 2160,
                height: 3840,
                fps: 60,
                sps_annex_b: vec![0, 0, 0, 1, 0x67],
                pps_annex_b: vec![0, 0, 0, 1, 0x68],
            },
            control_permitted: false,
            control_capabilities: ControlCapabilities {
                committed_text: true,
                key_repeat: true,
            },
        };
        assert!(encode(&envelope).is_ok());
        if let Signal::Offer { format, .. } = &mut envelope.body {
            format.fps = 61;
        }
        assert!(encode(&envelope).is_err());
    }

    #[test]
    fn descriptions_require_a_concrete_candidate_and_bounded_sdp() {
        let mut envelope = available(&token('a'));
        envelope.body = Signal::Answer {
            id: token('d'),
            description: Description {
                sdp: "v=0\r\n".into(),
                candidates: vec!["0.0.0.0:9000".parse().unwrap()],
            },
        };
        assert!(encode(&envelope).is_err());
        if let Signal::Answer { description, .. } = &mut envelope.body {
            description.candidates = vec!["127.0.0.1:9000".parse().unwrap()];
            description.sdp = "a".repeat(MAX_SDP_BYTES + 1);
        }
        assert!(encode(&envelope).is_err());
    }

    #[test]
    fn discovery_requires_current_nonce_account_device_and_unique_response() {
        let now = Instant::now();
        let mut tracker = DiscoveryTracker::default();
        let nonce = token('a');
        tracker
            .record(nonce.clone(), token('d'), Some("laptop".into()), now)
            .unwrap();
        let envelope = available(&nonce);
        assert!(!tracker.accept(&token('e'), &envelope, now));
        let mut other = envelope.clone();
        other.device_id = "other".into();
        assert!(!tracker.accept(&token('d'), &other, now));
        assert!(tracker.accept(&token('D'), &envelope, now));
        assert!(!tracker.accept(&token('d'), &envelope, now));
        assert!(!tracker.accept(&token('d'), &available(&token('f')), now));
    }

    #[test]
    fn stale_discovery_is_not_a_current_host() {
        let now = Instant::now();
        let mut tracker = DiscoveryTracker::default();
        let nonce = token('a');
        tracker
            .record(nonce.clone(), token('d'), None, now)
            .unwrap();
        assert!(!tracker.accept(&token('d'), &available(&nonce), now + FRESH_FOR));
    }

    #[test]
    fn confirmation_is_bound_and_consumed_only_once() {
        let now = Instant::now();
        let binding = ReplyBinding {
            account: token('a'),
            device_id: "laptop".into(),
            instance: token('b'),
        };
        let mut tracker = ChallengeTracker::default();
        let id = token('c');
        let nonce = tracker.issue(id.clone(), binding.clone(), now).unwrap();
        let mut other = binding.clone();
        other.instance = token('d');
        assert!(!tracker.confirm(&id, &nonce, &other, now));
        assert!(!tracker.confirm(&id, &token('f'), &binding, now));
        assert!(tracker.confirm(&id, &nonce, &binding, now));
        assert!(!tracker.confirm(&id, &nonce, &binding, now));
    }

    #[test]
    fn expired_invitation_never_opens_a_picker() {
        let now = Instant::now();
        let binding = ReplyBinding {
            account: token('a'),
            device_id: "laptop".into(),
            instance: token('b'),
        };
        let mut tracker = ChallengeTracker::default();
        let id = token('c');
        let nonce = tracker.issue(id.clone(), binding.clone(), now).unwrap();
        assert!(!tracker.confirm(&id, &nonce, &binding, now + FRESH_FOR));
    }

    #[test]
    fn pending_discovery_has_a_fixed_bound() {
        let now = Instant::now();
        let mut tracker = DiscoveryTracker::default();
        for n in 0..MAX_PENDING {
            tracker
                .record(format!("{n:064x}"), token('a'), None, now)
                .unwrap();
        }
        assert!(tracker.record(token('f'), token('a'), None, now).is_err());
        assert!(
            tracker
                .record(token('f'), token('a'), None, now + FRESH_FOR)
                .is_ok()
        );
    }

    #[test]
    fn diagnostics_do_not_include_sdp_or_tokens() {
        let mut envelope = available(&token('a'));
        envelope.body = Signal::Answer {
            id: token('d'),
            description: Description {
                sdp: "private SDP fingerprint".into(),
                candidates: vec!["127.0.0.1:9000".parse().unwrap()],
            },
        };
        let rendered = format!("{envelope:?}");
        assert!(!rendered.contains("private SDP"));
        assert!(!rendered.contains(&token('b')));
    }
    #[test]
    fn route_choice_round_trips_and_missing_choice_stays_direct() {
        let mut envelope = available(&token('a'));
        envelope.body = Signal::Probe {
            id: token('d'),
            generation: 1,
            want_control: true,
            sharing: false,
            route: SelectedRoute::ProviderRelay,
        };
        let decoded = decode(&encode(&envelope).unwrap()).unwrap();
        assert!(matches!(
            decoded.body,
            Signal::Probe {
                route: SelectedRoute::ProviderRelay,
                ..
            }
        ));
        let mut json = serde_json::to_value(envelope).unwrap();
        json["body"].as_object_mut().unwrap().remove("route");
        let decoded = decode(&serde_json::to_vec(&json).unwrap()).unwrap();
        assert!(matches!(
            decoded.body,
            Signal::Probe {
                route: SelectedRoute::Direct,
                ..
            }
        ));
    }

    #[test]
    fn provider_route_signal_requires_bound_fields_and_redacts_diagnostics() {
        let mut envelope = available(&token('a'));
        envelope.body = Signal::ProviderRoute {
            signal: ProviderRouteSignal::Ready {
                stream_id: token('d'),
                generation: 1,
                provider_session_id: "fixture-session".into(),
                nonce: token('e'),
            },
        };
        assert!(matches!(
            decode(&encode(&envelope).unwrap()).unwrap().body,
            Signal::ProviderRoute {
                signal: ProviderRouteSignal::Ready { .. }
            }
        ));
        assert!(!format!("{envelope:?}").contains("fixture-session"));
        assert!(!format!("{envelope:?}").contains(&token('e')));
        if let Signal::ProviderRoute {
            signal: ProviderRouteSignal::Ready { generation, .. },
        } = &mut envelope.body
        {
            *generation = 0;
        }
        assert!(encode(&envelope).is_err());
    }
}
