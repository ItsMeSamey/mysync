use crate::{Error, Result};
use peeroxide::{JoinOpts, SwarmConfig, SwarmConnection, SwarmHandle};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

/// Running, JavaScript-Hyperswarm-compatible discovery and encrypted UDX transport.
pub struct Network {
    handle: SwarmHandle,
    receiver: Mutex<mpsc::Receiver<SwarmConnection>>,
    connections: Mutex<HashMap<[u8; 32], SwarmConnection>>,
    task: tokio::task::JoinHandle<()>,
}

impl Network {
    pub async fn start(identity: &crate::Identity) -> Result<Arc<Self>> {
        let mut config = SwarmConfig::with_public_bootstrap();
        config.key_pair = Some(identity.keypair());
        let (task, handle, receiver) = peeroxide::spawn(config)
            .await
            .map_err(|e| Error::Protocol(format!("start Hyperswarm: {e}")))?;
        Ok(Arc::new(Self {
            handle,
            receiver: Mutex::new(receiver),
            connections: Mutex::new(HashMap::new()),
            task,
        }))
    }

    pub fn handle(&self) -> &SwarmHandle {
        &self.handle
    }

    pub async fn join(&self, topic: &[u8]) -> Result<[u8; 32]> {
        let discovery_key = topic_key(topic);
        let mut options = JoinOpts::default();
        options.server = true;
        options.client = true;
        self.handle
            .join(discovery_key, options)
            .await
            .map_err(|e| Error::Protocol(format!("join Hyperswarm topic: {e}")))?;
        Ok(discovery_key)
    }

    pub async fn leave(&self, topic: &[u8]) -> Result<()> {
        self.handle
            .leave(topic_key(topic))
            .await
            .map_err(|e| Error::Protocol(format!("leave Hyperswarm topic: {e}")))
    }

    /// Drains connection notifications and retains each encrypted stream until claimed.
    pub fn poll(&self) -> Vec<[u8; 32]> {
        let (Ok(mut receiver), Ok(mut connections)) =
            (self.receiver.lock(), self.connections.lock())
        else {
            return Vec::new();
        };
        let mut peers = Vec::new();
        while let Ok(connection) = receiver.try_recv() {
            let peer = *connection.remote_public_key();
            connections.insert(peer, connection);
            peers.push(peer);
        }
        peers
    }

    pub fn take(&self, peer: &[u8; 32]) -> Option<SwarmConnection> {
        self.connections.lock().ok()?.remove(peer)
    }
}

impl Drop for Network {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub fn topic_key(topic: &[u8]) -> [u8; 32] {
    peeroxide::discovery_key(topic)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topic_keys_are_stable_and_domain_sensitive() {
        assert_eq!(topic_key(b"calendar"), topic_key(b"calendar"));
        assert_ne!(topic_key(b"calendar"), topic_key(b"photos"));
    }
}
