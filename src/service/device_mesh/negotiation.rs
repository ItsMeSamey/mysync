//! Mesh v1 control exchange. Transport authentication and live admission are
//! checked by the owner before every transition; these values grant nothing alone.
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

pub(super) const MIN_MTU: u16 = 576;
pub(super) const MAX_MTU: u16 = 1280;
pub(super) const SETUP_TIMEOUT: Duration = Duration::from_secs(15);
type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Agreement {
    pub account: [u8; 32],
    pub initiator: [u8; 32],
    pub responder: [u8; 32],
    pub initiator_address: Ipv4Addr,
    pub responder_address: Ipv4Addr,
    pub initiator_nonce: [u8; 32],
    pub responder_nonce: [u8; 32],
    pub mtu: u16,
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

pub(super) struct Local {
    pub account: [u8; 32],
    pub local: [u8; 32],
    pub remote: [u8; 32],
    pub local_address: Ipv4Addr,
    pub remote_address: Ipv4Addr,
    pub initiated_here: bool,
    pub mtu: u16,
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
    local: Local,
    nonce: [u8; 32],
    deadline: Instant,
    phase: Phase,
    agreement: Option<Agreement>,
}
impl Negotiation {
    pub(super) fn new(local: Local, nonce: [u8; 32], now: Instant) -> Result<Self> {
        if local.local == local.remote
            || local.local_address == local.remote_address
            || !(MIN_MTU..=MAX_MTU).contains(&local.mtu)
            || nonce == [0; 32]
        {
            return Err("invalid mesh negotiation binding".into());
        }
        let phase = if local.initiated_here {
            Phase::Offer
        } else {
            Phase::Accept
        };
        Ok(Self {
            local,
            nonce,
            deadline: now + SETUP_TIMEOUT,
            phase,
            agreement: None,
        })
    }
    pub(super) fn deadline(&self) -> Instant {
        self.deadline
    }
    pub(super) fn replay(&self) -> Option<Control> {
        let value = self.agreement.clone()?;
        match (self.local.initiated_here, self.phase) {
            (true, Phase::Offer) => Some(Control::Offer(value)),
            (true, Phase::Confirm) => Some(Control::Confirm(value)),
            (false, Phase::Confirm) => Some(Control::Accept(value)),
            (false, Phase::ReadyQueued) => Some(Control::Ready(value)),
            _ => None,
        }
    }
    pub(super) fn ready(&self) -> Option<&Agreement> {
        (self.phase == Phase::Ready)
            .then_some(self.agreement.as_ref())
            .flatten()
    }
    /// Remote receipt of Ready can precede our local sender's completion poll.
    /// Exact-agreement data may wait in the bounded raw queue in this window,
    /// but cannot be delivered locally until ready() succeeds.
    pub(super) fn incoming_agreement(&self) -> Option<&Agreement> {
        if self.phase == Phase::Ready
            || (!self.local.initiated_here && self.phase == Phase::ReadyQueued)
        {
            self.agreement.as_ref()
        } else {
            None
        }
    }
    pub(super) fn initial(&mut self) -> Option<Control> {
        if !self.local.initiated_here {
            return None;
        }
        let agreement = Agreement {
            account: self.local.account,
            initiator: self.local.local,
            responder: self.local.remote,
            initiator_address: self.local.local_address,
            responder_address: self.local.remote_address,
            initiator_nonce: self.nonce,
            responder_nonce: [0; 32],
            mtu: self.local.mtu,
        };
        self.agreement = Some(agreement.clone());
        Some(Control::Offer(agreement))
    }
    fn identities(&self, value: &Agreement) -> bool {
        let (initiator, responder, ia, ra) = if self.local.initiated_here {
            (
                self.local.local,
                self.local.remote,
                self.local.local_address,
                self.local.remote_address,
            )
        } else {
            (
                self.local.remote,
                self.local.local,
                self.local.remote_address,
                self.local.local_address,
            )
        };
        value.account == self.local.account
            && value.initiator == initiator
            && value.responder == responder
            && value.initiator_address == ia
            && value.responder_address == ra
            && value.initiator_nonce != [0; 32]
            && (MIN_MTU..=MAX_MTU).contains(&value.mtu)
    }
    pub(super) fn receive(&mut self, control: Control, now: Instant) -> Result<Option<Control>> {
        if self.phase != Phase::Ready && now >= self.deadline {
            return Err("mesh negotiation deadline elapsed".into());
        }
        match control {
            Control::Offer(mut value) if !self.local.initiated_here => {
                if !self.identities(&value) || value.responder_nonce != [0; 32] {
                    return Err("mesh offer binding mismatch".into());
                }
                value.responder_nonce = self.nonce;
                value.mtu = value.mtu.min(self.local.mtu);
                if self.phase == Phase::Accept {
                    self.agreement = Some(value.clone());
                    self.phase = Phase::Confirm;
                } else if self.agreement.as_ref() != Some(&value) {
                    return Err("mesh offer changed during enrollment".into());
                }
                Ok(Some(Control::Accept(value)))
            }
            Control::Accept(value) if self.local.initiated_here => {
                if !self.identities(&value)
                    || value.initiator_nonce != self.nonce
                    || value.responder_nonce == [0; 32]
                    || value.mtu > self.local.mtu
                {
                    return Err("mesh acceptance binding mismatch".into());
                }
                if self.phase == Phase::Offer {
                    self.agreement = Some(value.clone());
                    self.phase = Phase::Confirm;
                } else if self.agreement.as_ref() != Some(&value) {
                    return Err("mesh acceptance changed during enrollment".into());
                }
                Ok(Some(Control::Confirm(value)))
            }
            Control::Confirm(value) if !self.local.initiated_here => {
                if self.agreement.as_ref() != Some(&value)
                    || !matches!(
                        self.phase,
                        Phase::Confirm | Phase::ReadyQueued | Phase::Ready
                    )
                {
                    return Err("mesh confirmation binding mismatch".into());
                }
                if self.phase != Phase::Ready {
                    self.phase = Phase::ReadyQueued;
                }
                Ok(Some(Control::Ready(value)))
            }
            Control::Ready(value) if self.local.initiated_here => {
                if self.agreement.as_ref() != Some(&value)
                    || !matches!(self.phase, Phase::Confirm | Phase::Ready)
                {
                    return Err("mesh ready binding mismatch".into());
                }
                self.phase = Phase::Ready;
                Ok(None)
            }
            _ => Err("mesh control role mismatch".into()),
        }
    }
    /// The responder does not expose readiness until its ordered Ready write has
    /// actually settled. Data uses the same queue, so cannot overtake that frame.
    pub(super) fn written(&mut self, control: &Control, now: Instant) -> Result<()> {
        if self.phase != Phase::Ready && now >= self.deadline {
            return Err("mesh negotiation deadline elapsed".into());
        }
        if let Control::Ready(value) = control {
            if self.local.initiated_here
                || self.agreement.as_ref() != Some(value)
                || !matches!(self.phase, Phase::ReadyQueued | Phase::Ready)
            {
                return Err("mesh ready write binding mismatch".into());
            }
            self.phase = Phase::Ready;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "negotiation_tests.rs"]
mod tests;
