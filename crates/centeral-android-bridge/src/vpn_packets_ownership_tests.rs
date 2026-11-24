//! Isolated native ownership/queue tests; no Provider, JNI VM, socket, TUN or account.
use super::*;
fn owner_json() -> String {
    json!({"account_generation":3,"provider_generation":"22".repeat(32),"binding":{
        "version":1,"account_public_key":"11".repeat(32),"operation":{"namespace":"33".repeat(16),"sequence":1},
        "session_id":"owned-session","peer_account":"44".repeat(32),"peer_device":"device", "network":{"mtu":1280,"ipv4":"10.4.0.2","ipv6":null,"dns":["1.1.1.1"]},
        "access":"internet_only","handshake_nonce":"55".repeat(16),"after_sequence":0}}).to_string()
}
fn owner() -> Owner {
    Owner::parse(&owner_json()).unwrap()
}
fn entry(runtime: Arc<tokio::runtime::Runtime>) -> Arc<Entry> {
    Arc::new(Entry {
        owner: owner(),
        runtime,
        state: Mutex::new(State::default()),
        changed: Condvar::new(),
        task: tokio::sync::Mutex::new(None),
    })
}
fn packet() -> Vec<u8> {
    let mut ip = vec![0u8; 24];
    ip[0] = 0x45;
    ip[2..4].copy_from_slice(&24u16.to_be_bytes());
    ip[8] = 64;
    ip[9] = 17;
    ip[12..16].copy_from_slice(&[10, 4, 0, 2]);
    ip[16..20].copy_from_slice(&[8, 8, 8, 8]);
    let mut frame = b"CVPN\x01\x00\x00\x18".to_vec();
    frame.extend(ip);
    frame
}
#[test]
fn dual_stack_drops_only_disallowed_ipv6_and_stop_stays_closed() {
    let runtime = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let mut entry = entry(runtime);
    let binding = &mut Arc::get_mut(&mut entry).unwrap().owner.binding;
    binding.network.ipv6 = Some("fd90::2".parse().unwrap());
    let mut denied = b"CVPN\x01\x00\x00\x30".to_vec();
    denied.resize(56, 0);
    denied[8] = 0x60;
    denied[13] = 8;
    denied[14] = 17;
    denied[16..32].copy_from_slice(&binding.network.ipv6.unwrap().octets());
    denied[32..48].copy_from_slice(&"fd91::1".parse::<std::net::Ipv6Addr>().unwrap().octets());
    denied[48..56].copy_from_slice(&[0, 53, 0, 53, 0, 8, 0, 1]);
    let mut public = denied.clone();
    public[32..48].copy_from_slice(
        &"2606:4700::1111"
            .parse::<std::net::Ipv6Addr>()
            .unwrap()
            .octets(),
    );
    assert!(
        entry
            .send(vec![denied.clone(), public.clone(), packet()])
            .unwrap()
    );
    assert_eq!(
        entry.state.lock().unwrap().outgoing.pop_front(),
        Some(vec![public, packet()])
    );
    // A zero IPv6 UDP checksum or damaged outer envelope still rejects the whole batch.
    for at in [0, 55] {
        let mut malformed = denied.clone();
        malformed[at] = 0;
        assert!(entry.send(vec![packet(), malformed, packet()]).is_err());
        assert!(entry.state.lock().unwrap().outgoing.is_empty());
    }
    entry.stop();
    assert!(entry.send(vec![denied]).is_err());
}
#[test]
fn outgoing_backpressure_is_whole_batch_and_stop_closes_admission() {
    let runtime = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let entry = entry(runtime);
    for _ in 0..QUEUED_BATCHES {
        assert!(entry.send(vec![packet(); MAX_PACKETS]).unwrap());
    }
    assert!(!entry.send(vec![packet()]).unwrap());
    assert_eq!(entry.state.lock().unwrap().outgoing.len(), QUEUED_BATCHES);
    assert!(entry.send(vec![packet(); MAX_PACKETS + 1]).is_err());
    assert_eq!(entry.state.lock().unwrap().outgoing.len(), QUEUED_BATCHES);
    entry.stop();
    assert!(entry.send(vec![packet()]).is_err());
    assert_eq!(entry.state.lock().unwrap().outgoing.len(), QUEUED_BATCHES);
}
#[test]
fn stop_timeout_retains_exact_join_handle_until_worker_actually_finishes() {
    let runtime = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let entry = entry(runtime.clone());
    let (release, waiting) = tokio::sync::oneshot::channel();
    let worker_entry = entry.clone();
    *entry.task.blocking_lock() = Some(runtime.spawn(async move {
        let _ = waiting.await;
        let mut state = worker_entry.state.lock().unwrap();
        state.queues_closed = true;
        state.failure = Some("Original lane acknowledgement unavailable".into());
    }));
    let pending = runtime
        .block_on(entry.join(Duration::from_millis(1)))
        .unwrap();
    assert_eq!(pending["joined"], false);
    assert_eq!(pending["queues_closed"], false);
    assert!(runtime.block_on(async { entry.task.lock().await.is_some() }));
    release.send(()).unwrap();
    let closed = runtime
        .block_on(entry.join(Duration::from_secs(1)))
        .unwrap();
    assert_eq!(closed["joined"], true);
    assert_eq!(closed["queues_closed"], true);
    assert_eq!(closed["provider_lane_closed"], false);
    assert_eq!(
        closed["failure"],
        "Original lane acknowledgement unavailable"
    );
    assert!(runtime.block_on(async { entry.task.lock().await.is_none() }));
}
#[test]
fn jni_golden_is_the_same_fixed_binary_record_used_by_kotlin() {
    let bytes = encode_batch(&[vec![0, 255, 128]]).unwrap();
    assert_eq!(
        bytes,
        vec![0x43, 0x56, 0x4a, 0x42, 1, 0, 0, 1, 0, 3, 0, 255, 128]
    );
    assert_eq!(decode_batch(&bytes).unwrap(), vec![vec![0, 255, 128]]);
}
#[test]
fn missing_handle_retirement_blocks_late_attach_and_reconciles_lost_release() {
    let mut value: Value = serde_json::from_str(&owner_json()).unwrap();
    value["binding"]["operation"]["namespace"] = hex::encode(rand::random::<[u8; 16]>()).into();
    let raw = value.to_string();
    let owner = Owner::parse(&raw).unwrap();
    let result: Value = serde_json::from_str(&retire(&raw, Duration::ZERO).unwrap()).unwrap();
    assert_eq!(result["joined"], true);
    assert_eq!(result["queues_closed"], true);
    assert_eq!(result["no_retained_worker"], true);
    assert_eq!(result["provider_lane_closed"], false);
    assert!(reserve(&owner, false).is_err());
    let first = release(&raw).unwrap();
    let replay = release(&raw).unwrap();
    assert_eq!(first, replay);
    // Only this test's synthetic namespace is removed, after all its calls completed.
    retirements().lock().unwrap().remove(&scope(&owner));
}
