use std::collections::HashMap;

use libudx::UdxStreamControl;
use peeroxide_dht::secret_stream::SecretStreamKeepAlive;

#[derive(Clone)]
pub(crate) struct ConnectionInfo {
    pub is_initiator: bool,
    pub id: u64,
    /// Whether the transport has reached the usable/open state.
    pub opened: bool,
    /// Control handle for actively closing the winning/losing transport.
    pub control: Option<UdxStreamControl>,
    /// Encrypted writer used to probe the live route after network changes.
    pub keep_alive: Option<SecretStreamKeepAlive>,
}

pub(crate) struct ConnectionSet {
    by_public_key: HashMap<[u8; 32], ConnectionInfo>,
}

impl ConnectionSet {
    pub fn new() -> Self {
        Self {
            by_public_key: HashMap::new(),
        }
    }

    pub fn has(&self, public_key: &[u8; 32]) -> bool {
        self.by_public_key.contains_key(public_key)
    }

    pub fn get(&self, public_key: &[u8; 32]) -> Option<&ConnectionInfo> {
        self.by_public_key.get(public_key)
    }

    pub fn add(&mut self, public_key: [u8; 32], info: ConnectionInfo) {
        self.by_public_key.insert(public_key, info);
    }

    pub fn remove(&mut self, public_key: &[u8; 32]) -> bool {
        self.by_public_key.remove(public_key).is_some()
    }

    pub fn remove_if_id(&mut self, public_key: &[u8; 32], id: u64) -> bool {
        if self
            .by_public_key
            .get(public_key)
            .is_some_and(|info| info.id == id)
        {
            self.by_public_key.remove(public_key);
            true
        } else {
            false
        }
    }

    pub fn len(&self) -> usize {
        self.by_public_key.len()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&[u8; 32], &ConnectionInfo)> {
        self.by_public_key.iter()
    }

    pub fn controls(&self) -> Vec<UdxStreamControl> {
        self.by_public_key
            .values()
            .filter_map(|info| info.control.clone())
            .collect()
    }

    pub fn keep_alive_handles(&self) -> Vec<(u64, SecretStreamKeepAlive)> {
        self.by_public_key
            .values()
            .filter_map(|info| info.keep_alive.clone().map(|handle| (info.id, handle)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_and_has() {
        let mut set = ConnectionSet::new();
        let pk = [1u8; 32];
        assert!(!set.has(&pk));
        set.add(
            pk,
            ConnectionInfo {
                is_initiator: true,
                id: 1,
                opened: true,
                control: None,
                keep_alive: None,
            },
        );
        assert!(set.has(&pk));
        assert_eq!(set.len(), 1);
    }

    #[test]
    fn remove() {
        let mut set = ConnectionSet::new();
        let pk = [2u8; 32];
        set.add(
            pk,
            ConnectionInfo {
                is_initiator: false,
                id: 2,
                opened: true,
                control: None,
                keep_alive: None,
            },
        );
        assert!(set.remove(&pk));
        assert!(!set.has(&pk));
        assert_eq!(set.len(), 0);
    }

    #[test]
    fn get_info() {
        let mut set = ConnectionSet::new();
        let pk = [3u8; 32];
        set.add(
            pk,
            ConnectionInfo {
                is_initiator: true,
                id: 1,
                opened: true,
                control: None,
                keep_alive: None,
            },
        );
        let info = set.get(&pk).expect("should exist");
        assert!(info.is_initiator);
    }

    #[test]
    fn stale_close_cannot_remove_replacement() {
        let mut set = ConnectionSet::new();
        let pk = [4u8; 32];
        set.add(
            pk,
            ConnectionInfo {
                is_initiator: true,
                id: 10,
                opened: true,
                control: None,
                keep_alive: None,
            },
        );
        set.add(
            pk,
            ConnectionInfo {
                is_initiator: false,
                id: 11,
                opened: false,
                control: None,
                keep_alive: None,
            },
        );

        assert!(!set.remove_if_id(&pk, 10));
        assert!(set.has(&pk));
        assert_eq!(set.get(&pk).map(|info| info.id), Some(11));
    }
}
