//! Account rendezvous and encrypted peeroxide transport.

use blake2::{Blake2b512, Digest};
use peeroxide::{JoinOpts, SwarmConfig, SwarmConnection, SwarmHandle, discovery_key, spawn};
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use tokio::sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore, mpsc, oneshot};

const CONNECTION_QUEUE: usize = 256;
const INCOMING_QUEUE: usize = 1_024;
const NETWORK_OUTGOING_QUEUE_BYTES: usize = 64 * 1024 * 1024;
const NETWORK_INCOMING_QUEUE_BYTES: usize = 64 * 1024 * 1024;
const MAX_TRANSPORT_CONNECTIONS: usize = 32_768;
const MAX_DIRECT_ENDPOINTS: usize = 32;
const PEER_SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
#[derive(Clone)]
struct ConnectionEntry {
    generation: u64,
    sender: mpsc::Sender<OutgoingFrame>,
}

struct OutgoingFrame {
    bytes: Arc<[u8]>,
    _byte_permit: OwnedSemaphorePermit,
    ack: oneshot::Sender<Result<(), String>>,
}

type ConnectionRegistry = Arc<Mutex<HashMap<[u8; 32], ConnectionEntry>>>;

fn connection_generation_is_current(
    connections: &ConnectionRegistry,
    peer: &[u8; 32],
    generation: u64,
) -> bool {
    connections.lock().is_ok_and(|registry| {
        registry
            .get(peer)
            .is_some_and(|entry| entry.generation == generation)
    })
}

#[derive(Debug)]
pub enum NetworkEvent {
    Connected {
        peer: [u8; 32],
    },
    Disconnected {
        peer: [u8; 32],
    },
    Frame {
        peer: [u8; 32],
        bytes: Vec<u8>,
        _byte_permit: OwnedSemaphorePermit,
    },
}

/// Running account-scoped Hyperswarm and its retained encrypted streams.
pub struct Swarm {
    local_public_key: [u8; 32],
    handle: SwarmHandle,
    connections: ConnectionRegistry,
    incoming: AsyncMutex<mpsc::Receiver<NetworkEvent>>,
    swarm_task: tokio::task::JoinHandle<()>,
    connection_task: tokio::task::JoinHandle<()>,
    outgoing_bytes: Arc<Semaphore>,
}

impl fmt::Debug for Swarm {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Swarm")
            .field("connections", &self.connection_count())
            .finish()
    }
}

impl Swarm {
    pub fn connected_keys(&self) -> Vec<[u8; 32]> {
        self.connections
            .lock()
            .map(|connections| connections.keys().copied().collect())
            .unwrap_or_default()
    }

    pub fn is_connected(&self, peer: &[u8; 32]) -> bool {
        self.connections
            .lock()
            .is_ok_and(|connections| connections.contains_key(peer))
    }

    pub fn connection_count(&self) -> usize {
        self.connections
            .lock()
            .map_or(0, |connections| connections.len())
    }

    pub fn local_public_key(&self) -> [u8; 32] {
        self.local_public_key
    }

    /// Looks up an account through its private internal rendezvous key.
    pub async fn connect_account(&self, public_key: [u8; 32]) -> Result<(), String> {
        let mut options = JoinOpts::default();
        options.server = false;
        options.client = true;
        self.handle
            .join(account_discovery_key(&public_key), options)
            .await
            .map_err(|error| format!("connect account: {error}"))
    }

    /// Stops discovery for an account after an explicit trust disconnect.
    pub async fn disconnect_account(&self, public_key: [u8; 32]) -> Result<(), String> {
        self.handle
            .leave(account_discovery_key(&public_key))
            .await
            .map_err(|error| format!("disconnect account discovery: {error}"))
    }

    /// Announces a short-lived device-pairing rendezvous. The code itself is
    /// the capability; the account seed is still transferred only through the
    /// retained encrypted peer stream after the provider validates it.
    pub async fn announce_pairing_code(&self, code: &str) -> Result<(), String> {
        let mut options = JoinOpts::default();
        options.server = true;
        options.client = false;
        self.handle
            .join(pairing_discovery_key(code), options)
            .await
            .map_err(|error| format!("announce pairing code: {error}"))
    }

    /// Stops advertising a device-pairing rendezvous once its capability is
    /// consumed or expired.
    pub async fn unannounce_pairing_code(&self, code: &str) -> Result<(), String> {
        self.handle
            .leave(pairing_discovery_key(code))
            .await
            .map_err(|error| format!("stop pairing-code announcement: {error}"))
    }

    /// Connects with only the human-readable pairing code. This avoids
    /// requiring users to paste the QR payload's account metadata.
    pub async fn connect_pairing_code(&self, code: &str) -> Result<(), String> {
        let mut options = JoinOpts::default();
        options.server = false;
        options.client = true;
        self.handle
            .join(pairing_discovery_key(code), options)
            .await
            .map_err(|error| format!("connect pairing code: {error}"))
    }

    /// Also try the peer's explicit transport identity. Device-invite QR codes
    /// currently carry the account key, which is the transport key for the
    /// account's first device; code rendezvous remains active as the fallback
    /// for linked devices with independent transport keys.
    pub async fn connect_peer(&self, public_key: [u8; 32]) -> Result<(), String> {
        self.handle
            .join_peer(public_key)
            .await
            .map_err(|error| format!("connect peer: {error}"))
    }

    pub async fn connect_peer_at(
        &self,
        public_key: [u8; 32],
        endpoints: &[String],
    ) -> Result<(), String> {
        if endpoints.is_empty() {
            return Err("no invite endpoints were provided".into());
        }
        if endpoints.len() > MAX_DIRECT_ENDPOINTS {
            return Err("too many invite endpoints were provided".into());
        }
        let mut addresses = Vec::with_capacity(endpoints.len());
        for endpoint in endpoints {
            let address = endpoint
                .parse::<std::net::SocketAddr>()
                .map_err(|error| format!("invalid invite endpoint {endpoint:?}: {error}"))?;
            addresses.push(peeroxide::Ipv4Peer {
                host: address.ip().to_string(),
                port: address.port(),
            });
        }
        self.handle
            .join_peer_at(public_key, addresses)
            .await
            .map_err(|error| format!("connect peer at invite endpoint: {error}"))
    }

    pub async fn local_endpoints(&self) -> Vec<String> {
        let Ok(port) = self.handle.dht().local_port().await else {
            return Vec::new();
        };
        self.handle
            .dht()
            .noise_addresses4(port)
            .await
            .into_iter()
            .filter_map(|address| {
                address
                    .host
                    .parse::<std::net::IpAddr>()
                    .ok()
                    .map(|host| std::net::SocketAddr::new(host, address.port).to_string())
            })
            .take(MAX_DIRECT_ENDPOINTS)
            .collect()
    }

    pub async fn send(&self, peer: [u8; 32], bytes: Vec<u8>) -> Result<(), String> {
        self.send_shared(peer, Arc::from(bytes)).await
    }

    pub(crate) async fn send_shared(&self, peer: [u8; 32], bytes: Arc<[u8]>) -> Result<(), String> {
        validate_frame_size(bytes.len())?;
        let byte_permits = u32::try_from(bytes.len().max(1))
            .map_err(|_| "peer frame exceeds queue byte budget".to_string())?;
        let byte_permit = tokio::time::timeout(
            PEER_SEND_TIMEOUT,
            self.outgoing_bytes.clone().acquire_many_owned(byte_permits),
        )
        .await
        .map_err(|_| "peer send byte budget timed out".to_string())?
        .map_err(|_| "peer send byte budget is unavailable".to_string())?;
        let (generation, sender) = self
            .connections
            .lock()
            .map_err(|_| "peer connection registry is unavailable".to_string())?
            .get(&peer)
            .map(|entry| (entry.generation, entry.sender.clone()))
            .ok_or_else(|| "peer is not connected".to_string())?;
        let (ack_tx, ack_rx) = oneshot::channel();
        match tokio::time::timeout(
            PEER_SEND_TIMEOUT,
            sender.send(OutgoingFrame {
                bytes,
                _byte_permit: byte_permit,
                ack: ack_tx,
            }),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err("peer connection closed".into()),
            Err(_) => {
                self.disconnect_generation(peer, generation);
                return Err("peer send queue timed out".into());
            }
        }
        match tokio::time::timeout(PEER_SEND_TIMEOUT, ack_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("peer connection closed before write completed".into()),
            Err(_) => {
                self.disconnect_generation(peer, generation);
                Err("peer stream write timed out".into())
            }
        }
    }

    fn disconnect_generation(&self, peer: [u8; 32], generation: u64) -> bool {
        self.connections
            .lock()
            .map(|mut connections| {
                if connections
                    .get(&peer)
                    .is_some_and(|entry| entry.generation == generation)
                {
                    connections.remove(&peer);
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false)
    }

    /// Closes the retained encrypted stream to a peer immediately.
    pub fn disconnect(&self, peer: [u8; 32]) -> bool {
        self.connections
            .lock()
            .map(|mut connections| connections.remove(&peer).is_some())
            .unwrap_or(false)
    }

    pub async fn receive(&self) -> Option<NetworkEvent> {
        self.incoming.lock().await.recv().await
    }
}

impl Drop for Swarm {
    fn drop(&mut self) {
        self.connection_task.abort();
        self.swarm_task.abort();
    }
}

/// Starts one device on the account rendezvous key.
pub async fn start(keypair: peeroxide::KeyPair) -> Result<Arc<Swarm>, String> {
    let account_public_key = keypair.public_key;
    start_for_account(keypair, account_public_key).await
}

/// Starts a device-specific transport identity on an account's rendezvous key.
pub async fn start_for_account(
    keypair: peeroxide::KeyPair,
    account_public_key: [u8; 32],
) -> Result<Arc<Swarm>, String> {
    let local_public_key = keypair.public_key;
    let mut config = SwarmConfig::with_public_bootstrap();
    config.key_pair = Some(keypair);
    let (swarm_task, handle, mut connection_rx) = spawn(config)
        .await
        .map_err(|error| format!("swarm spawn: {error}"))?;

    // Device invites carry direct endpoint hints for same-LAN pairing. Make
    // this transport identity resolvable through HyperDHT's explicit-peer
    // path as well as through account and pairing-code rendezvous topics.
    if let Err(error) = handle.listen().await {
        swarm_task.abort();
        return Err(format!("listen for explicit peers: {error}"));
    }

    let mut options = JoinOpts::default();
    options.server = true;
    options.client = false;
    if let Err(error) = handle
        .join(account_discovery_key(&account_public_key), options)
        .await
    {
        swarm_task.abort();
        return Err(format!("announce account: {error}"));
    }

    let connections = Arc::new(Mutex::new(HashMap::new()));
    let connection_registry = connections.clone();
    let (incoming_tx, incoming_rx) = mpsc::channel(INCOMING_QUEUE);
    let incoming_bytes = Arc::new(Semaphore::new(NETWORK_INCOMING_QUEUE_BYTES));
    let outgoing_bytes = Arc::new(Semaphore::new(NETWORK_OUTGOING_QUEUE_BYTES));
    let connection_task = tokio::spawn(async move {
        while let Some(connection) = connection_rx.recv().await {
            spawn_connection(
                connection,
                connection_registry.clone(),
                incoming_tx.clone(),
                incoming_bytes.clone(),
            );
        }
    });

    Ok(Arc::new(Swarm {
        local_public_key,
        handle,
        connections,
        incoming: AsyncMutex::new(incoming_rx),
        swarm_task,
        connection_task,
        outgoing_bytes,
    }))
}

fn spawn_connection(
    mut connection: SwarmConnection,
    connections: ConnectionRegistry,
    incoming: mpsc::Sender<NetworkEvent>,
    incoming_bytes: Arc<Semaphore>,
) {
    let peer = *connection.remote_public_key();
    let (outgoing_tx, mut outgoing_rx) = mpsc::channel(CONNECTION_QUEUE);
    let generation = rand::random::<u64>();
    if let Ok(mut registry) = connections.lock() {
        if !registry.contains_key(&peer) && registry.len() >= MAX_TRANSPORT_CONNECTIONS {
            return;
        }
        registry.insert(
            peer,
            ConnectionEntry {
                generation,
                sender: outgoing_tx,
            },
        );
    } else {
        return;
    }
    tokio::spawn(async move {
        let connected_permit = match incoming.reserve().await {
            Ok(permit) => permit,
            Err(_) => {
                if let Ok(mut registry) = connections.lock()
                    && registry
                        .get(&peer)
                        .is_some_and(|entry| entry.generation == generation)
                {
                    registry.remove(&peer);
                }
                return;
            }
        };
        if !connection_generation_is_current(&connections, &peer, generation) {
            return;
        }
        connected_permit.send(NetworkEvent::Connected { peer });
        loop {
            tokio::select! {
                outgoing = outgoing_rx.recv() => {
                    let Some(OutgoingFrame { bytes, _byte_permit, ack }) = outgoing else {
                        break;
                    };
                    if !connection_generation_is_current(&connections, &peer, generation) {
                        let _ = ack.send(Err("peer connection was replaced".into()));
                        break;
                    }
                    match tokio::time::timeout(
                        PEER_SEND_TIMEOUT,
                        connection.peer.stream.write(&bytes),
                    )
                    .await
                    {
                        Ok(Ok(())) => {
                            let _ = ack.send(Ok(()));
                        }
                        Ok(Err(error)) => {
                            let message = format!("peer stream write failed: {error}");
                            let _ = ack.send(Err(message));
                            break;
                        }
                        Err(_) => {
                            let _ = ack.send(Err("peer stream write timed out".into()));
                            break;
                        }
                    }
                }
                result = connection.peer.stream.read() => {
                    match result {
                        Ok(Some(bytes)) => {
                            if validate_frame_size(bytes.len()).is_err() {
                                break;
                            }
                            let byte_permits = match u32::try_from(bytes.len().max(1)) {
                                Ok(permits) => permits,
                                Err(_) => break,
                            };
                            let byte_permit = match incoming_bytes
                                .clone()
                                .acquire_many_owned(byte_permits)
                                .await
                            {
                                Ok(permit) => permit,
                                Err(_) => break,
                            };
                            let permit = match incoming.reserve().await {
                                Ok(permit) => permit,
                                Err(_) => break,
                            };
                            let current = connections.lock().is_ok_and(|registry| {
                                if registry
                                    .get(&peer)
                                    .is_some_and(|entry| entry.generation == generation)
                                {
                                    permit.send(NetworkEvent::Frame {
                                        peer,
                                        bytes,
                                        _byte_permit: byte_permit,
                                    });
                                    true
                                } else {
                                    false
                                }
                            });
                            if !current {
                                break;
                            }
                        }
                        Ok(None) | Err(_) => break,
                    }
                }
            }
        }
        let Ok(disconnected_permit) = incoming.reserve().await else {
            return;
        };
        if let Ok(mut registry) = connections.lock()
            && registry
                .get(&peer)
                .is_some_and(|entry| entry.generation == generation)
        {
            registry.remove(&peer);
            disconnected_permit.send(NetworkEvent::Disconnected { peer });
        }
    });
}

fn validate_frame_size(len: usize) -> Result<(), String> {
    if len > centeral_core::protocol::MAX_FRAME_SIZE {
        Err("peer frame exceeds maximum size".into())
    } else {
        Ok(())
    }
}

fn account_discovery_key(public_key: &[u8; 32]) -> [u8; 32] {
    discovery_key(public_key)
}

fn pairing_discovery_key(code: &str) -> [u8; 32] {
    let mut hash = Blake2b512::new();
    hash.update(b"centeral device pairing rendezvous");
    hash.update(code.trim().to_ascii_uppercase().as_bytes());
    let mut key = [0_u8; 32];
    key.copy_from_slice(&hash.finalize()[..32]);
    discovery_key(&key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_frame_size_limit_applies_before_transport_queueing() {
        assert!(validate_frame_size(centeral_core::protocol::MAX_FRAME_SIZE).is_ok());
        assert!(validate_frame_size(centeral_core::protocol::MAX_FRAME_SIZE + 1).is_err());
    }

    #[test]
    fn replaced_connection_generation_is_not_current() {
        let peer = [7_u8; 32];
        let (sender, _receiver) = mpsc::channel(1);
        let connections = Arc::new(Mutex::new(HashMap::from([(
            peer,
            ConnectionEntry {
                generation: 2,
                sender,
            },
        )])));
        assert!(connection_generation_is_current(&connections, &peer, 2));
        assert!(!connection_generation_is_current(&connections, &peer, 1));
    }

    #[test]
    fn pairing_codes_are_case_and_whitespace_insensitive() {
        assert_eq!(
            pairing_discovery_key("cnt-abcd-1234"),
            pairing_discovery_key("  CNT-ABCD-1234  ")
        );
        assert_ne!(
            pairing_discovery_key("CNT-ABCD-1234"),
            pairing_discovery_key("CNT-ABCD-1235")
        );
    }

    #[test]
    fn account_rendezvous_is_stable_and_identity_specific() {
        assert_eq!(
            account_discovery_key(&[1; 32]),
            account_discovery_key(&[1; 32])
        );
        assert_ne!(
            account_discovery_key(&[1; 32]),
            account_discovery_key(&[2; 32])
        );
    }

    #[tokio::test]
    #[ignore = "requires access to the public HyperDHT bootstrap nodes"]
    async fn two_peeroxide_instances_exchange_encrypted_frames() {
        let first_key = peeroxide::KeyPair::from_seed([41; 32]);
        let first_public = first_key.public_key;
        let second_key = peeroxide::KeyPair::from_seed([42; 32]);
        let second_public = second_key.public_key;
        let first = start(first_key).await.unwrap();
        let second = start(second_key).await.unwrap();
        second.connect_account(first_public).await.unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                if let Some(NetworkEvent::Connected { peer }) = second.receive().await
                    && peer == first_public
                {
                    break;
                }
            }
        })
        .await
        .unwrap();
        second
            .send(first_public, b"encrypted ping".to_vec())
            .await
            .unwrap();
        let bytes = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                if let Some(NetworkEvent::Frame { peer, bytes, .. }) = first.receive().await
                    && peer == second_public
                {
                    break bytes;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(bytes, b"encrypted ping");
    }

    #[tokio::test]
    #[ignore = "requires access to the public HyperDHT bootstrap nodes"]
    async fn explicit_lan_endpoint_connects_without_topic_discovery() {
        let first_key = peeroxide::KeyPair::from_seed([51; 32]);
        let first_public = first_key.public_key;
        let second_key = peeroxide::KeyPair::from_seed([52; 32]);
        let second_public = second_key.public_key;
        let first = start(first_key).await.unwrap();
        let second = start(second_key).await.unwrap();
        let endpoints = first
            .local_endpoints()
            .await
            .into_iter()
            .filter(|endpoint| endpoint.starts_with("192.168.1."))
            .collect::<Vec<_>>();
        assert!(!endpoints.is_empty());
        second
            .connect_peer_at(first_public, &endpoints)
            .await
            .unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                if let Some(NetworkEvent::Connected { peer }) = second.receive().await
                    && peer == first_public
                {
                    break;
                }
            }
        })
        .await
        .expect("explicit endpoint did not connect");
        assert!(first.connected_keys().contains(&second_public));
    }
}
