//! P2P networking — peeroxide swarm + connection management.

use peeroxide::{JoinOpts, SwarmConfig, SwarmConnection, SwarmHandle, discovery_key, spawn};
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

/// Wrapper around the peeroxide swarm.
pub struct Swarm {
    pub handle: SwarmHandle,
    conn_rx: Mutex<mpsc::Receiver<SwarmConnection>>,
    connections: Mutex<HashMap<[u8; 32], SwarmConnection>>,
    task: tokio::task::JoinHandle<()>,
}

impl fmt::Debug for Swarm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Swarm").finish()
    }
}

impl Swarm {
    /// Drain newly established peers without blocking and retain their streams
    /// for a sync or tunnel session.
    pub fn poll_connections(&self) -> Vec<[u8; 32]> {
        let Ok(mut receiver) = self.conn_rx.lock() else {
            return Vec::new();
        };
        let Ok(mut connections) = self.connections.lock() else {
            return Vec::new();
        };
        let mut connected = Vec::new();
        while let Ok(connection) = receiver.try_recv() {
            let key = *connection.remote_public_key();
            connections.insert(key, connection);
            connected.push(key);
        }
        connected
    }
}

impl Drop for Swarm {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Start the Hyperswarm with the given keypair.
pub async fn start(keypair: peeroxide::KeyPair) -> Result<Arc<Swarm>, String> {
    let mut config = SwarmConfig::with_public_bootstrap();
    config.key_pair = Some(keypair);

    let (task, handle, conn_rx) = spawn(config)
        .await
        .map_err(|e| format!("swarm spawn: {e}"))?;

    Ok(Arc::new(Swarm {
        handle,
        conn_rx: Mutex::new(conn_rx),
        connections: Mutex::new(HashMap::new()),
        task,
    }))
}

/// Join a topic for peer discovery.
pub async fn join_topic(handle: &SwarmHandle, topic_name: &[u8]) -> Result<(), String> {
    let topic = discovery_key(topic_name);
    let mut opts = JoinOpts::default();
    opts.server = true;
    opts.client = true;
    handle
        .join(topic, opts)
        .await
        .map_err(|e| format!("join topic: {e}"))?;
    Ok(())
}

/// Leave a topic.
pub async fn leave_topic(handle: &SwarmHandle, topic_name: &[u8]) -> Result<(), String> {
    let topic = discovery_key(topic_name);
    handle
        .leave(topic)
        .await
        .map_err(|e| format!("leave topic: {e}"))?;
    Ok(())
}
