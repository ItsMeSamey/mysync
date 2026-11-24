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
            if matches!(event, NetworkEvent::Connected { peer: actual, .. } if actual == peer) {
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
                Some(NetworkEvent::Disconnected { peer: actual, .. }) if actual == peer => {
                    panic!("connection lost at frame {n}")
                }
                None => panic!("event stream ended at frame {n}"),
                _ => {}
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn primary_start_discovers_already_advertised_linked_device() {
    timeout(Duration::from_secs(30), async {
        // All three nodes use a private loopback DHT. The bootstrap's own
        // account is unrelated, and no public DNS or bootstrap is contacted.
        let bootstrap = local_swarm().await;
        let bootstrap_port = bootstrap.handle.dht().local_port().await.unwrap();
        let primary_identity = peeroxide::KeyPair::from_seed(rand::random());
        let account = primary_identity.public_key;
        let linked_identity = peeroxide::KeyPair::from_seed(rand::random());
        let linked_key = linked_identity.public_key;
        let config_for = |identity| {
            let mut config = SwarmConfig::default();
            config.key_pair = Some(identity);
            config.dht.dht.bootstrap = vec![format!("127.0.0.1:{bootstrap_port}")];
            config.dht.dht.port = 0;
            config.dht.dht.host = "127.0.0.1".into();
            config.dht.dht.ephemeral = Some(false);
            config.dht.dht.firewalled = false;
            config.dht.dht.filter_node = None;
            config.dht.network_watch_interval = None;
            config
        };
        let linked = start_with_config(config_for(linked_identity), account)
            .await
            .unwrap();
        // Match Android's existing startup: advertise its distinct transport
        // identity and look up its account before the primary device returns.
        linked.connect_account(account).await.unwrap();
        linked.handle.flush().await.unwrap();
        assert!(linked.handle.peers().is_empty().await.unwrap());

        // Do not explicitly connect or refresh either side after this point.
        // The primary must initiate through its normal startup account join,
        // well before the retained linked device's 600--720 second refresh.
        let primary = start_with_config(config_for(primary_identity), account)
            .await
            .unwrap();
        tokio::join!(
            wait_connected(&primary, linked_key),
            wait_connected(&linked, account)
        );
        assert!(
            primary
                .handle
                .connections()
                .get(&linked_key)
                .await
                .unwrap()
                .expect("primary connection must be tracked")
                .is_initiator,
            "the returning primary must dial without a linked-device refresh"
        );
        let (sent_to_linked, sent_to_primary) = tokio::join!(
            primary.send(linked_key, b"primary after restart".to_vec()),
            linked.send(account, b"retained linked device".to_vec())
        );
        sent_to_linked.unwrap();
        sent_to_primary.unwrap();
        assert!(matches!(linked.receive().await,
            Some(NetworkEvent::Frame { peer, bytes, .. })
                if peer == account && bytes == b"primary after restart"));
        assert!(matches!(primary.receive().await,
            Some(NetworkEvent::Frame { peer, bytes, .. })
                if peer == linked_key && bytes == b"retained linked device"));
    })
    .await
    .expect("late primary startup did not reconnect through account discovery");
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
            if matches!(event, NetworkEvent::Disconnected { peer: actual, .. } if actual == peer) {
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
    let (generation_lifetime, superseded) = oneshot::channel();
    let registry = Arc::new(Mutex::new(ConnectionTable::from(HashMap::from([(
        peer,
        ConnectionEntry {
            observation: None,
            liveness: Arc::new(GenerationClosure::default()),
            generation: 2,
            last_connected_generation: Some(2),
            sender,
            stop: Some(stop),
            _generation_lifetime: generation_lifetime,
        },
    )]))));
    let (sender, mut events) = mpsc::channel(1);
    let budget = Arc::new(IncomingBudget::new());
    let incoming = IncomingPeer {
        budget: budget.peer(peer).unwrap(),
        events: IncomingEvents {
            sender,
            budget,
            bytes: Arc::new(Semaphore::new(NETWORK_INCOMING_QUEUE_BYTES)),
        },
    };
    assert!(!request_connection_stop(&registry, peer, Some(1)));
    let (_old_generation_lifetime, old_superseded) = oneshot::channel();
    finish_connection(&registry, &incoming, peer, 1, old_superseded).await;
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
    finish_connection(&registry, &incoming, peer, 2, superseded).await;
    assert!(
        matches!(events.recv().await.map(|incoming| incoming.event), Some(NetworkEvent::Disconnected { peer: actual, .. }) if actual == peer)
    );
    assert!(!registry.lock().unwrap().contains_key(&peer));
    let (_duplicate_generation_lifetime, duplicate_superseded) = oneshot::channel();
    finish_connection(&registry, &incoming, peer, 2, duplicate_superseded).await;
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
    let (generation_lifetime, superseded) = oneshot::channel();
    let registry = Arc::new(Mutex::new(ConnectionTable::from(HashMap::from([(
        peer,
        ConnectionEntry {
            observation: None,
            liveness: Arc::new(GenerationClosure::default()),
            generation: 1,
            last_connected_generation: Some(1),
            sender,
            stop: Some(stop),
            _generation_lifetime: generation_lifetime,
        },
    )]))));
    let (sender, mut events) = mpsc::channel(1);
    let budget = Arc::new(IncomingBudget::new());
    let incoming = IncomingPeer {
        budget: budget.peer(peer).unwrap(),
        events: IncomingEvents {
            sender,
            budget,
            bytes: Arc::new(Semaphore::new(NETWORK_INCOMING_QUEUE_BYTES)),
        },
    };
    let (slot, admission) = incoming.reserve(0).await.unwrap();
    slot.send(AdmittedNetworkEvent {
        event: NetworkEvent::Connected {
            peer,
            generation: 1,
        },
        admission,
    });
    let cleanup = finish_connection(&registry, &incoming, peer, 1, superseded);
    tokio::pin!(cleanup);
    tokio::select! {
        biased;
        _ = &mut cleanup => panic!("cleanup lost the queued event"),
        _ = std::future::ready(()) => {},
    }
    assert!(!connection_generation_is_current(&registry, &peer, 1));
    let (sender, _new_outgoing) = mpsc::channel(1);
    let (stop, _new_stopped) = oneshot::channel();
    let (generation_lifetime, _new_superseded) = oneshot::channel();
    registry.lock().unwrap().insert(
        peer,
        ConnectionEntry {
            observation: None,
            liveness: Arc::new(GenerationClosure::default()),
            generation: 2,
            last_connected_generation: Some(2),
            sender,
            stop: Some(stop),
            _generation_lifetime: generation_lifetime,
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
    timeout(Duration::from_secs(5), async {
        // One physical peer fills its admission window, not the shared queue.
        for _ in 0..PEER_INCOMING_SLOTS + 1 {
            second
                .send(first.local_public_key(), vec![42])
                .await
                .unwrap();
        }
        while first.incoming.lock().await.len() != PEER_INCOMING_SLOTS {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("fixture did not fill the peer admission window");
    first.handle.suspend().await.unwrap();
    timeout(Duration::from_secs(3), async {
        while first.is_connected(&peer) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("transport closure left peer admission open behind a full peer window");
    // Draining accepted frames must eventually deliver the normal lifecycle
    // notification, not silently discard the closed generation.
    wait_disconnected(&first, peer).await;
}

#[cfg(feature = "physical-android-proof")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qualification_shutdown_waits_for_real_connection_child_backpressure() {
    let (mut first, mut second) = connected_pair().await;
    let first_key = first.local_public_key();
    let second_key = second.local_public_key();
    let outcome = timeout(Duration::from_secs(20), async {
        // Real encrypted traffic holds every admission permit for this peer.
        // No consumer is running yet, so its final Disconnected cannot enqueue.
        for sequence in 0..PEER_INCOMING_SLOTS {
            second
                .send(first_key, (sequence as u64).to_le_bytes().to_vec())
                .await?;
        }
        while first.incoming.lock().await.len() != PEER_INCOMING_SLOTS {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let mut preparing = Box::pin(first.prepare_qualification_shutdown());
        tokio::select! {
            biased;
            result = &mut preparing => {
                return Err(format!("qualification ended before releasing event capacity: {result:?}"));
            }
            _ = async {
                loop {
                    if first.orderly_test_shutdown.lock().await.destroy_result == Some(Ok(())) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            } => {}
        }
        if first.connection_task.is_finished()
            || first.incoming.lock().await.len() != PEER_INCOMING_SLOTS
        {
            return Err("fixture lost the blocked original connection child".into());
        }
        // Cancel only the readiness waiter after observing the successful real
        // destroy receipt. Retry must retain that receipt and the same tasks.
        drop(preparing);
        let (prepared, drained) = tokio::join!(first.prepare_qualification_shutdown(), async {
            let mut frames = 0usize;
            let mut disconnected = false;
            while let Some(event) = first.receive().await {
                match event {
                    NetworkEvent::Frame { peer, bytes, .. } => {
                        if peer != second_key
                            || bytes != (frames as u64).to_le_bytes()
                            || disconnected
                        {
                            return Err("accepted encrypted frames changed during shutdown".to_owned());
                        }
                        frames += 1;
                    }
                    NetworkEvent::Disconnected { peer, .. }
                        if peer == second_key && !disconnected =>
                    {
                        disconnected = true;
                    }
                    _ => return Err("unexpected shutdown lifecycle event".to_owned()),
                }
            }
            if frames != PEER_INCOMING_SLOTS || !disconnected {
                return Err("shutdown lost accepted frames or final Disconnected".to_owned());
            }
            Ok(())
        });
        prepared?;
        drained?;
        Ok::<(), String>(())
    })
    .await;

    // Always attempt ordinary cleanup of both real peers before asserting the
    // regression result. A failed/timed-out cleanup never becomes a test pass.
    async fn finish(swarm: &mut Arc<Swarm>) -> Result<(), String> {
        let (prepared, ()) = tokio::join!(swarm.prepare_qualification_shutdown(), async {
            while swarm.receive().await.is_some() {}
        });
        prepared?;
        let exclusive =
            Arc::get_mut(swarm).ok_or("qualification fixture retains another network owner")?;
        exclusive.join_qualification_shutdown().await
    }
    let first_cleanup = timeout(Duration::from_secs(10), finish(&mut first)).await;
    let second_cleanup = timeout(Duration::from_secs(10), finish(&mut second)).await;
    assert!(
        matches!(&first_cleanup, Ok(Ok(()))),
        "first cleanup: {first_cleanup:?}"
    );
    assert!(
        matches!(&second_cleanup, Ok(Ok(()))),
        "second cleanup: {second_cleanup:?}"
    );
    assert!(
        matches!(&outcome, Ok(Ok(()))),
        "backpressure proof: {outcome:?}"
    );
}

#[tokio::test]
async fn generation_pinned_send_rejects_replacement_before_queueing() {
    let swarm = local_swarm().await;
    let peer = [21; 32];
    let (sender, mut outgoing) = mpsc::channel(1);
    let (stop, mut stopped) = oneshot::channel();
    let (generation_lifetime, _superseded) = oneshot::channel();
    swarm.connections.lock().unwrap().insert(
        peer,
        ConnectionEntry {
            observation: None,
            liveness: Arc::new(GenerationClosure::default()),
            generation: 2,
            last_connected_generation: Some(2),
            sender,
            stop: Some(stop),
            _generation_lifetime: generation_lifetime,
        },
    );
    assert!(
        swarm
            .send_shared_on_generation(peer, 1, Arc::from(&b"old replay"[..]))
            .await
            .is_err()
    );
    assert!(matches!(
        outgoing.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        stopped.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(swarm.is_current_generation(&peer, 2));
}

#[tokio::test]
async fn byte_budget_wait_does_not_move_send_to_replacement_generation() {
    check_byte_budget_wait_on_replacement(false).await;
}

#[tokio::test]
async fn retiring_writer_cancels_send_waiting_for_shared_bytes() {
    check_byte_budget_wait_on_replacement(true).await;
}

async fn check_byte_budget_wait_on_replacement(retire_writer: bool) {
    let swarm = local_swarm().await;
    let peer = [22; 32];
    let (sender, mut old_outgoing) = mpsc::channel(1);
    let (stop, _old_stopped) = oneshot::channel();
    let (generation_lifetime, _old_superseded) = oneshot::channel();
    swarm.connections.lock().unwrap().insert(
        peer,
        ConnectionEntry {
            observation: None,
            liveness: Arc::new(GenerationClosure::default()),
            generation: 1,
            last_connected_generation: Some(1),
            sender,
            stop: Some(stop),
            _generation_lifetime: generation_lifetime,
        },
    );
    let budget = swarm
        .outgoing_bytes
        .clone()
        .acquire_many_owned(NETWORK_OUTGOING_QUEUE_BYTES as u32)
        .await
        .unwrap();
    let send = swarm.send_shared_on_generation(peer, 1, Arc::from(&b"old replay"[..]));
    tokio::pin!(send);
    tokio::select! {
        biased;
        result = &mut send => panic!("full byte budget did not block send: {result:?}"),
        _ = std::future::ready(()) => {},
    }
    let (sender, mut new_outgoing) = mpsc::channel(1);
    let (stop, mut new_stopped) = oneshot::channel();
    let (generation_lifetime, _new_superseded) = oneshot::channel();
    swarm.connections.lock().unwrap().insert(
        peer,
        ConnectionEntry {
            observation: None,
            liveness: Arc::new(GenerationClosure::default()),
            generation: 2,
            last_connected_generation: Some(2),
            sender,
            stop: Some(stop),
            _generation_lifetime: generation_lifetime,
        },
    );
    if retire_writer {
        // Other peers may hold the global byte budget past this writer's exit.
        old_outgoing.close();
    } else {
        drop(budget);
    }
    let error = timeout(Duration::from_secs(1), &mut send)
        .await
        .expect("send must finish when its writer retires or budget returns")
        .unwrap_err();
    if retire_writer {
        assert_eq!(error, "peer connection closed");
    }
    assert!(matches!(
        old_outgoing.try_recv(),
        Err(mpsc::error::TryRecvError::Empty | mpsc::error::TryRecvError::Disconnected)
    ));
    assert!(matches!(
        new_outgoing.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        new_stopped.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(swarm.is_current_generation(&peer, 2));
}

#[tokio::test]
async fn dropping_uncommitted_reservation_restores_send_capacity() {
    let swarm = local_swarm().await;
    let result = timeout(Duration::from_secs(1), async {
        let peer = [23; 32];
        let (sender, mut outgoing) = mpsc::channel(1);
        let (stop, mut stopped) = oneshot::channel();
        let (generation_lifetime, _superseded) = oneshot::channel();
        swarm
            .connections
            .lock()
            .map_err(|_| "fixture connection registry is unavailable")?
            .insert(
                peer,
                ConnectionEntry {
                    observation: None,
                    liveness: Arc::new(GenerationClosure::default()),
                    generation: 1,
                    last_connected_generation: Some(1),
                    sender,
                    stop: Some(stop),
                    _generation_lifetime: generation_lifetime,
                },
            );

        const CANCELED: &[u8] = b"cancel";
        const NEXT: &[u8] = b"commit";
        // Leave exactly one payload's byte capacity alongside the one-slot queue.
        let _byte_hold = swarm
            .outgoing_bytes
            .clone()
            .acquire_many_owned((NETWORK_OUTGOING_QUEUE_BYTES - CANCELED.len()) as u32)
            .await
            .map_err(|error| error.to_string())?;
        let reservation = swarm
            .reserve_shared(peer, Some(1), Arc::from(CANCELED))
            .await?;
        if !matches!(outgoing.try_recv(), Err(mpsc::error::TryRecvError::Empty)) {
            return Err("an uncommitted reservation enqueued a frame".into());
        }

        let send = swarm.send_shared_on_generation(peer, 1, Arc::from(NEXT));
        tokio::pin!(send);
        std::future::poll_fn(|context| {
            let outcome = match std::future::Future::poll(send.as_mut(), context) {
                std::task::Poll::Pending => Ok(()),
                std::task::Poll::Ready(result) => Err(format!(
                    "later send passed an occupied reservation: {result:?}"
                )),
            };
            std::task::Poll::Ready(outcome)
        })
        .await?;

        // Cancellation must release both resources so this ordinary send can finish.
        drop(reservation);
        let (sent, observed) = tokio::join!(send, async {
            let frame = outgoing
                .recv()
                .await
                .ok_or("fixture outgoing channel closed")?;
            if frame.bytes.as_ref() != NEXT {
                return Err("canceled payload reached the outgoing queue".into());
            }
            if !matches!(outgoing.try_recv(), Err(mpsc::error::TryRecvError::Empty)) {
                return Err("reservation cancellation emitted an extra frame".into());
            }
            frame
                .ack
                .send(Ok(None))
                .map_err(|_| "send finished before its write acknowledgement")?;
            Ok::<(), String>(())
        });
        observed?;
        sent?;
        if !swarm.is_current_generation(&peer, 1)
            || !matches!(stopped.try_recv(), Err(oneshot::error::TryRecvError::Empty))
        {
            return Err("dropping the reservation closed the live connection".into());
        }
        Ok::<(), String>(())
    })
    .await;
    // Both futures and all capacity owners leave scope before transport cleanup.
    let cleanup = timeout(Duration::from_secs(3), async {
        let mut swarm = Arc::try_unwrap(swarm)
            .map_err(|_| "reservation fixture retained its swarm".to_string())?;
        swarm.shutdown_owned_for_test().await
    })
    .await;
    assert!(
        matches!(&cleanup, Ok(Ok(()))),
        "fixture cleanup failed: {cleanup:?}; test: {result:?}"
    );
    assert!(
        matches!(&result, Ok(Ok(()))),
        "uncommitted reservation cancellation: {result:?}"
    );
}
