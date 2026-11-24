//! Private candidate: capabilities are observations of one authenticated transport.
//! The account signature proves account/device binding, not this optional field.
//! Call `record_authenticated` only after that proof and the network's current-
//! generation check. Every use also supplies the current generation; no fallback.
use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Default)]
pub(super) struct Capabilities(Mutex<HashMap<[u8; 32], (u64, bool)>>);

impl Capabilities {
    pub(super) fn record_authenticated(&self, peer: [u8; 32], generation: u64, supported: bool) {
        let mut peers = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A delayed event must never replace a newer accepted transport observation.
        if peers
            .get(&peer)
            .is_some_and(|(observed, _)| *observed > generation)
        {
            return;
        }
        peers.insert(peer, (generation, supported));
    }

    pub(super) fn observed(&self, peer: &[u8; 32]) -> Option<(u64, bool)> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(peer)
            .copied()
    }

    pub(super) fn supports(&self, peer: &[u8; 32], current_generation: u64) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(peer)
            .is_some_and(|observed| *observed == (current_generation, true))
    }

    pub(super) fn disconnect(&self, peer: &[u8; 32], generation: u64) {
        let mut peers = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if peers
            .get(peer)
            .is_some_and(|(observed, _)| *observed == generation)
        {
            peers.remove(peer);
        }
    }

    pub(super) fn clear(&self) {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_never_falls_back_across_transport_replacement() {
        let caps = Capabilities::default();
        let peer = [7; 32];
        caps.record_authenticated(peer, 2, true);
        assert!(caps.supports(&peer, 2));
        assert!(!caps.supports(&peer, 3));
        caps.record_authenticated(peer, 3, false);
        caps.record_authenticated(peer, 2, true);
        caps.disconnect(&peer, 2);
        assert!(!caps.supports(&peer, 2));
        assert!(!caps.supports(&peer, 3));
        caps.record_authenticated(peer, 4, true);
        caps.disconnect(&peer, 3);
        assert!(caps.supports(&peer, 4));
        caps.disconnect(&peer, 4);
        assert!(!caps.supports(&peer, 4));
    }

    #[test]
    fn provider_stop_clears_capability_observations() {
        let caps = Capabilities::default();
        caps.record_authenticated([1; 32], 1, true);
        caps.clear();
        assert!(!caps.supports(&[1; 32], 1));
    }
}
