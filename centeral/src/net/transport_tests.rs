//! Real encrypted loopback transport regressions; no public bootstrap or benchmarks.
use super::*;
use std::time::Duration;
use tokio::time::timeout;

async fn local_swarm() -> Arc<Swarm> {
    local_swarm_with_identity(peeroxide::KeyPair::from_seed(rand::random())).await
}

async fn local_swarm_with_identity(keypair: peeroxide::KeyPair) -> Arc<Swarm> {
    let account = keypair.public_key;
    let mut config = SwarmConfig::default();
    config.key_pair = Some(keypair);
    config.dht.dht.bootstrap.clear();
    config.dht.dht.port = 0;
    config.dht.dht.host = "127.0.0.1".into();
    config.dht.dht.ephemeral = Some(false);
    config.dht.dht.firewalled = false;
    config.dht.dht.filter_node = None;
    config.dht.network_watch_interval = None;
    timeout(Duration::from_secs(10), start_with_config(config, account))
        .await
        .expect("local bootstrap stalled")
        .expect("local bootstrap failed")
}

async fn wait_connected(swarm: &Swarm, peer: [u8; 32]) {
    timeout(Duration::from_secs(10), async {
        while let Some(event) = swarm.receive().await {
            if matches!(event, NetworkEvent::Connected { peer: actual } if actual == peer) {
                return;
            }
        }
        panic!("event stream closed before connection");
    })
    .await
    .expect("local connection stalled");
}

async fn connected_pair() -> (Arc<Swarm>, Arc<Swarm>) {
    let (first, second) = tokio::join!(local_swarm(), local_swarm());
    let port = first.handle.dht().local_port().await.unwrap();
    second
        .connect_peer_at(first.local_public_key(), &[format!("127.0.0.1:{port}")])
        .await
        .unwrap();
    tokio::join!(
        wait_connected(&first, second.local_public_key()),
        wait_connected(&second, first.local_public_key())
    );
    (first, second)
}

async fn send_messages(swarm: &Swarm, peer: [u8; 32], tag: u8) {
    for n in 0..3u64 {
        // Larger than UDX's framed receive-pressure limit, so a framed read
        // really suspends with a partially consumed header/body.
        let mut payload = vec![tag; 6 * 1024 * 1024];
        payload[..8].copy_from_slice(&n.to_le_bytes());
        swarm
            .send(peer, payload)
            .await
            .expect("encrypted write failed");
    }
}

async fn receive_messages(swarm: &Swarm, peer: [u8; 32], tag: u8) {
    for n in 0..3u64 {
        loop {
            match swarm.receive().await {
                Some(NetworkEvent::Frame {
                    peer: actual,
                    bytes,
                    ..
                }) if actual == peer => {
                    assert_eq!(bytes.len(), 6 * 1024 * 1024);
                    assert_eq!(&bytes[..8], &n.to_le_bytes());
                    assert!(bytes[8..].iter().all(|&b| b == tag), "payload corrupted");
                    break;
                }
                Some(NetworkEvent::Disconnected { peer: actual }) if actual == peer => {
                    panic!("connection lost at frame {n}")
                }
                None => panic!("event stream ended at frame {n}"),
                _ => {}
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn duplex_large_frames_preserve_read_progress() {
    let (first, second) = connected_pair().await;
    timeout(Duration::from_secs(40), async {
        tokio::join!(
            send_messages(&first, second.local_public_key(), 0x31),
            send_messages(&second, first.local_public_key(), 0x62),
            receive_messages(&first, second.local_public_key(), 0x62),
            receive_messages(&second, first.local_public_key(), 0x31),
        );
    })
    .await
    .expect("duplex transfer stalled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_way_large_frames_preserve_bytes() {
    let (first, second) = connected_pair().await;
    timeout(Duration::from_secs(40), async {
        tokio::join!(
            send_messages(&first, second.local_public_key(), 0x41),
            receive_messages(&second, first.local_public_key(), 0x41),
        );
    })
    .await
    .expect("one-way transfer stalled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peer_frame_boundary_rejects_oversize_without_disconnect() {
    let (first, second) = connected_pair().await;
    let peer = second.local_public_key();
    assert!(
        first
            .send(peer, vec![0x37; MAX_PEER_FRAME_SIZE + 1])
            .await
            .is_err()
    );
    assert!(first.is_connected(&peer));
    let payload = vec![0x58; MAX_PEER_FRAME_SIZE];
    timeout(Duration::from_secs(40), async {
        let (sent, received) = tokio::join!(first.send(peer, payload), second.receive());
        sent.unwrap();
        match received {
            Some(NetworkEvent::Frame { bytes, .. }) => {
                assert_eq!(bytes.len(), MAX_PEER_FRAME_SIZE);
                assert!(bytes.iter().all(|&byte| byte == 0x58));
            }
            event => panic!("expected boundary payload, got {event:?}"),
        }
        first.send(peer, b"after boundary".to_vec()).await.unwrap();
        assert!(matches!(second.receive().await,
            Some(NetworkEvent::Frame { bytes, .. }) if bytes == b"after boundary"));
    })
    .await
    .expect("boundary transfer stalled");
    assert!(first.is_connected(&peer));
}

async fn wait_disconnected(swarm: &Swarm, peer: [u8; 32]) {
    timeout(Duration::from_secs(3), async {
        while let Some(event) = swarm.receive().await {
            if matches!(event, NetworkEvent::Disconnected { peer: actual } if actual == peer) {
                return;
            }
        }
        panic!("event stream closed without disconnect");
    })
    .await
    .expect("disconnect was not delivered to local consumer");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn explicit_disconnect_notifies_consumer() {
    let (first, second) = connected_pair().await;
    let peer = first.local_public_key();
    assert!(second.disconnect(peer));
    assert!(!second.is_connected(&peer));
    assert!(!second.disconnect(peer));
    wait_disconnected(&second, peer).await;
}

#[tokio::test]
async fn old_connection_cleanup_cannot_remove_or_close_its_replacement() {
    let peer = [3; 32];
    let (sender, _outgoing) = mpsc::channel(1);
    let (stop, mut stopped) = oneshot::channel();
    let registry = Arc::new(Mutex::new(HashMap::from([(
        peer,
        ConnectionEntry {
            generation: 2,
            sender,
            stop: Some(stop),
        },
    )])));
    let (incoming, mut events) = mpsc::channel(1);
    assert!(!request_connection_stop(&registry, peer, Some(1)));
    finish_connection(&registry, &incoming, peer, 1).await;
    assert!(connection_generation_is_current(&registry, &peer, 2));
    assert!(matches!(
        stopped.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        events.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    assert!(request_connection_stop(&registry, peer, Some(2)));
    assert!(!connection_generation_is_current(&registry, &peer, 2));
    assert!(registry.lock().unwrap().contains_key(&peer));
    assert_eq!(stopped.await, Ok(()));
    finish_connection(&registry, &incoming, peer, 2).await;
    assert!(
        matches!(events.recv().await, Some(NetworkEvent::Disconnected { peer: actual }) if actual == peer)
    );
    assert!(!registry.lock().unwrap().contains_key(&peer));
    finish_connection(&registry, &incoming, peer, 2).await;
    assert!(matches!(
        events.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn timeout_close_path_notifies_consumer() {
    let (first, second) = connected_pair().await;
    let peer = first.local_public_key();
    let generation = second
        .connections
        .lock()
        .unwrap()
        .get(&peer)
        .unwrap()
        .generation;
    assert!(second.disconnect_generation(peer, generation));
    assert!(!second.is_connected(&peer));
    wait_disconnected(&second, peer).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dropping_swarm_releases_owned_connection_tasks() {
    let (first, second) = connected_pair().await;
    let connections = Arc::downgrade(&first.connections);
    drop(first);
    timeout(Duration::from_secs(3), async {
        while connections.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("connection tasks outlived their Swarm");
    drop(second);
}

#[tokio::test]
async fn cleanup_waits_for_queue_space_without_closing_a_replacement() {
    let peer = [5; 32];
    let (sender, _outgoing) = mpsc::channel(1);
    let (stop, _stopped) = oneshot::channel();
    let registry = Arc::new(Mutex::new(HashMap::from([(
        peer,
        ConnectionEntry {
            generation: 1,
            sender,
            stop: Some(stop),
        },
    )])));
    let (incoming, mut events) = mpsc::channel(1);
    incoming
        .send(NetworkEvent::Connected { peer })
        .await
        .unwrap();
    let cleanup = finish_connection(&registry, &incoming, peer, 1);
    tokio::pin!(cleanup);
    tokio::select! {
        biased;
        _ = &mut cleanup => panic!("cleanup lost the queued event"),
        _ = std::future::ready(()) => {},
    }
    assert!(!connection_generation_is_current(&registry, &peer, 1));
    let (sender, _new_outgoing) = mpsc::channel(1);
    let (stop, _new_stopped) = oneshot::channel();
    registry.lock().unwrap().insert(
        peer,
        ConnectionEntry {
            generation: 2,
            sender,
            stop: Some(stop),
        },
    );
    events.recv().await.unwrap();
    cleanup.await;
    assert!(connection_generation_is_current(&registry, &peer, 2));
    assert!(matches!(
        events.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn provider_restart_restores_pending_account_discovery() {
    let dir = tempfile::tempdir().unwrap();
    let endpoint = dir.path().join("endpoint.json");
    let identity = peeroxide::KeyPair::from_seed(rand::random());
    let public = hex::encode(identity.public_key);
    let remote = peeroxide::KeyPair::from_seed(rand::random()).public_key;
    let swarm = local_swarm_with_identity(identity.clone()).await;
    let provider = crate::service::start_with_identity_at(
        dir.path().join("data"),
        Some(swarm.clone()),
        Some(public.clone()),
        &endpoint,
    )
    .await
    .unwrap();
    let client = centeral_sdk::Client::connect_to("qa.restart", &endpoint)
        .await
        .unwrap();
    client
        .request(centeral_sdk::protocol::Request::Connect {
            public_key: hex::encode(remote),
            message: Some("persist this request".into()),
        })
        .await
        .unwrap();
    assert!(
        swarm
            .handle
            .status(account_discovery_key(&remote))
            .await
            .unwrap()
            .is_some()
    );
    let weak = Arc::downgrade(&swarm);
    drop(client);
    drop(provider);
    drop(swarm);
    timeout(Duration::from_secs(3), async {
        while weak.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("old provider did not stop");
    let swarm = local_swarm_with_identity(identity).await;
    let _provider = crate::service::start_with_identity_at(
        dir.path().join("data"),
        Some(swarm.clone()),
        Some(public),
        &endpoint,
    )
    .await
    .unwrap();
    timeout(Duration::from_secs(3), async {
        while swarm
            .handle
            .status(account_discovery_key(&remote))
            .await
            .unwrap()
            .is_none()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("provider restart forgot persisted account discovery");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn suspended_transport_closes_admission_with_full_event_queue() {
    let (first, second) = connected_pair().await;
    let peer = second.local_public_key();
    for _ in 0..INCOMING_QUEUE + 2 {
        second
            .send(first.local_public_key(), vec![42])
            .await
            .unwrap();
    }
    timeout(Duration::from_secs(5), async {
        while first.incoming.lock().await.len() != INCOMING_QUEUE {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("fixture did not fill the incoming event queue");
    first.handle.suspend().await.unwrap();
    timeout(Duration::from_secs(3), async {
        while first.is_connected(&peer) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("transport closure left peer admission open behind a full event queue");
    // Draining accepted frames must eventually deliver the normal lifecycle
    // notification, not silently discard the closed generation.
    wait_disconnected(&first, peer).await;
}
