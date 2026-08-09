use std::collections::HashMap;

use libudx::UdxStreamControl;

pub(crate) struct ConnectionInfo {
    pub is_initiator: bool,
    pub id: u64,
    /// Whether the transport has reached the usable/open state.
    pub opened: bool,
    /// Control handle for actively closing the winning/losing transport.
    pub control: Option<UdxStreamControl>,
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
        if self.by_public_key.get(public_key).is_some_and(|info| info.id == id) {
            self.by_public_key.remove(public_key);
            true
        } else {
            false
        }
    }

    pub fn mark_opened(
        &mut self,
        public_key: &[u8; 32],
        id: u64,
        control: UdxStreamControl,
    ) -> bool {
        let Some(info) = self.by_public_key.get_mut(public_key) else {
            return false;
        };
        if info.id != id || info.opened {
            return false;
        }
        info.opened = true;
        info.control = Some(control);
        true
    }

    pub fn len(&self) -> usize {
        self.by_public_key.len()
    }

    pub fn controls(&self) -> Vec<UdxStreamControl> {
        self.by_public_key
            .values()
            .filter_map(|info| info.control.clone())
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
            },
        );
        set.add(
            pk,
            ConnectionInfo {
                is_initiator: false,
                id: 11,
                opened: false,
                control: None,
            },
        );

        assert!(!set.remove_if_id(&pk, 10));
        assert!(set.has(&pk));
        assert_eq!(set.get(&pk).map(|info| info.id), Some(11));
    }

}
