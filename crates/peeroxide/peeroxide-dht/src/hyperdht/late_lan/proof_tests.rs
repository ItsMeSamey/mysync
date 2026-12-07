use super::*;
use tokio::sync::oneshot;

async fn endpoint(rt: &UdxRuntime) -> (UdxSocket, SocketAddr) {
    let s = rt.create_socket().await.unwrap();
    s.bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let a = s.local_addr().await.unwrap();
    assert!(a.ip().is_loopback());
    (s, a)
}

fn advert(addr: SocketAddr, id: u32) -> NoisePayload {
    NoisePayload {
        version: 1,
        error: 0,
        firewall: FIREWALL_UNKNOWN,
        holepunch: None,
        addresses4: vec![Ipv4Peer {
            host: addr.ip().to_string(),
            port: addr.port(),
        }],
        addresses6: vec![],
        udx: Some(UdxInfo {
            version: 1,
            id: id.into(),
            seq: 0,
            reusable_socket: false,
        }),
        secret_stream: None,
        relay_through: None,
        relay_addresses: None,
    }
}

// The production selector intentionally excludes loopback. Supply only its
// mask-selection output; endpoint addresses and stream ids still come from
// the real Noise exchange, and every UDP socket is actually bound to loopback.
fn arm(
    owner: &Arc<RelayOwner>,
    noise: &NoiseWrapResult,
    listen: &UdxSocket,
    cookie: [u8; 16],
) -> LateLanProofStage {
    let transcript = noise.lan.as_ref().unwrap();
    let local = &transcript.local.addresses[0];
    let bound = listen.address().unwrap().unwrap();
    assert_eq!(
        (local.host.as_str(), local.port),
        ("127.0.0.1", bound.port())
    );
    let remote = &transcript.peer.addresses[0];
    let endpoint = SocketAddr::new(remote.host.parse().unwrap(), remote.port);
    let route = owner.control.route_snapshot().unwrap();
    assert!(owner.route.same_transport_path(&route));
    let registration = register_selected(
        &owner.control,
        &route,
        listen,
        transcript.peer.stream_id,
        endpoint,
    )
    .unwrap();
    let evidence = LocalCandidateEvidence {
        endpoint,
        local_address: std::net::Ipv4Addr::LOCALHOST,
        netmask: "255.0.0.0".parse().unwrap(),
        prefix_len: 8,
        interface_index: None,
    };
    LateLanProofStage::arm(
        LateLanStage {
            listener_lease: None,
            owner: Arc::downgrade(owner),
            route,
            evidence,
            network: owner.network.load(Ordering::Acquire),
            registration,
        },
        cookie,
    )
    .unwrap()
}

async fn exercise(complete: bool) {
    let rt = UdxRuntime::new().unwrap();
    let relay = UdxRuntime::new().unwrap();
    let (old_a, oa) = endpoint(&rt).await;
    let (old_b, ob) = endpoint(&rt).await;
    let (lan_a, la) = endpoint(&rt).await;
    let (lan_b, lb) = endpoint(&rt).await;
    let (fsa, fa) = endpoint(&relay).await;
    let (fsb, fb) = endpoint(&relay).await;
    let ka = crate::noise::keypair_from_seed(&[1; 32]);
    let kb = crate::noise::keypair_from_seed(&[2; 32]);
    let mut ia = NoiseWrap::new_initiator(ka, kb.public_key);
    let mut ib = NoiseWrap::new_responder(kb);
    ib.recv(&ia.send(&advert(la, 1)).unwrap()).unwrap();
    ia.recv(&ib.send(&advert(lb, 2)).unwrap()).unwrap();
    let na = ia.finalize().unwrap();
    let nb = ib.finalize().unwrap();
    let lega = relay.create_stream(10).await.unwrap();
    let legb = relay.create_stream(20).await.unwrap();
    lega.relay_to(&legb).unwrap();
    legb.relay_to(&lega).unwrap();
    lega.connect(&fsa, 1, oa).await.unwrap();
    legb.connect(&fsb, 2, ob).await.unwrap();
    let ra = rt.create_stream(1).await.unwrap();
    let rb = rt.create_stream(2).await.unwrap();
    ra.connect(&old_a, 10, fa).await.unwrap();
    rb.connect(&old_b, 20, fb).await.unwrap();
    let (sa, sb) = tokio::join!(
        create_secret_stream_from_session(ra.into_async_stream(), &na, None, None),
        create_secret_stream_from_session(rb.into_async_stream(), &nb, None, None)
    );
    fn relay_owner(leg: UdxStream) -> (JoinHandle<()>, oneshot::Sender<()>, oneshot::Receiver<()>) {
        let (stop, stopped) = oneshot::channel();
        let (done, finished) = oneshot::channel();
        (
            tokio::spawn(async move {
                let _ = stopped.await;
                leg.destroy().await.unwrap();
                let _ = done.send(());
            }),
            stop,
            finished,
        )
    }
    let (ta, stop_a, done_a) = relay_owner(lega);
    let (tb, stop_b, done_b) = relay_owner(legb);
    let mut a =
        PeerConnection::with_remote_addr(sa.unwrap(), na.remote_public_key, fa, old_a, Some(ta));
    let mut b =
        PeerConnection::with_remote_addr(sb.unwrap(), nb.remote_public_key, fb, old_b, Some(tb));
    let owner_a = RelayOwner::new(&a, Arc::new(AtomicU64::new(1))).unwrap();
    let owner_b = RelayOwner::new(&b, Arc::new(AtomicU64::new(1))).unwrap();
    let ca = &owner_a.control;
    let cb = &owner_b.control;
    let (before_a, before_b) = tokio::join!(ca.confirm_remote(), cb.confirm_remote());
    before_a.unwrap();
    before_b.unwrap();
    // Never transmit a sender secret on the encrypted channel until its opposite
    // has seen it on the candidate. Only directional receive cookies go first.
    let cookie_a = [10; 16];
    let cookie_b = [20; 16];
    let a_stage = arm(&owner_a, &na, &lan_a, cookie_a);
    let b_stage = arm(&owner_b, &nb, &lan_b, cookie_b);
    a.stream.write(&cookie_a).await.unwrap();
    b.stream.write(&cookie_b).await.unwrap();
    let for_a = a.stream.read().await.unwrap().unwrap().try_into().unwrap();
    let for_b = b.stream.read().await.unwrap().unwrap().try_into().unwrap();
    if !complete {
        // Both send to the right live socket with stale cookies. Neither
        // waiter is satisfied; cancellation must release both stage owners.
        let no_match = tokio::time::timeout(Duration::from_millis(200), async {
            tokio::join!(a_stage.observe([31; 16]), b_stage.observe([32; 16]))
        })
        .await;
        assert!(no_match.is_err());
        let a_stage = arm(&owner_a, &na, &lan_a, [41; 16]);
        let b_stage = arm(&owner_b, &nb, &lan_b, [42; 16]);
        let (seen_a, seen_b) = tokio::join!(a_stage.observe([42; 16]), b_stage.observe([41; 16]));
        let (seen_a, seen_b) = (seen_a.unwrap(), seen_b.unwrap());
        // Returning our observation instead of the opposite side's receipt is
        // a concrete wrong-direction response, guaranteed distinct by observe.
        b.stream.write(&seen_a.receipt()).await.unwrap();
        let reflected = a.stream.read().await.unwrap().unwrap().try_into().unwrap();
        assert!(seen_a.verify(reflected).is_none());
        owner_b.network.fetch_add(1, Ordering::AcqRel);
        assert!(!seen_b.is_current());
        drop(seen_b);
        assert!(owner_a.route.same_route(&ca.route_snapshot().unwrap()));
        assert!(owner_b.route.same_route(&cb.route_snapshot().unwrap()));
    } else {
        let (seen_a, seen_b) = tokio::join!(a_stage.observe(for_a), b_stage.observe(for_b));
        let (seen_a, seen_b) = (seen_a.unwrap(), seen_b.unwrap());
        a.stream.write(&seen_a.receipt()).await.unwrap();
        b.stream.write(&seen_b.receipt()).await.unwrap();
        let echoed_a = a.stream.read().await.unwrap().unwrap().try_into().unwrap();
        let echoed_b = b.stream.read().await.unwrap().unwrap().try_into().unwrap();
        let auth_a = seen_a.verify(echoed_a).unwrap();
        let auth_b = seen_b.verify(echoed_b).unwrap();
        let selected_a = auth_a.commit().unwrap();
        let selected_b = auth_b.commit().unwrap();
        assert_eq!(
            owner_a.observation.snapshot().unwrap().revision(),
            selected_a.revision()
        );
        assert_eq!(
            owner_b.observation.snapshot().unwrap().revision(),
            selected_b.revision()
        );
        assert_eq!(ca.current_remote_addr(), Some(lb));
        assert_eq!(cb.current_remote_addr(), Some(la));
        a.stream.write(b"proven candidate").await.unwrap();
        assert_eq!(b.stream.read().await.unwrap().unwrap(), b"proven candidate");
        b.stream.write(b"direct reply").await.unwrap();
        assert_eq!(a.stream.read().await.unwrap().unwrap(), b"direct reply");
        cb.restore_retained_prior(&selected_b).unwrap();
        assert!(owner_b.observation.snapshot().is_none());
        a.stream.write(b"after peer rollback").await.unwrap();
        assert_eq!(
            b.stream.read().await.unwrap().unwrap(),
            b"after peer rollback"
        );
        ca.confirm_remote().await.unwrap();
        assert!(owner_a.observation.snapshot().is_none());
        assert!(owner_a.current() && owner_b.current());
        drop(arm(&owner_a, &na, &lan_a, [61; 16]));
        drop(arm(&owner_b, &nb, &lan_b, [62; 16]));
    }
    b.stream.write(b"relay intact").await.unwrap();
    assert_eq!(a.stream.read().await.unwrap().unwrap(), b"relay intact");
    assert_eq!(a.stream.handshake_hash(), &na.handshake_hash);
    assert_eq!(b.stream.handshake_hash(), &na.handshake_hash);
    let (end_a, end_b) = tokio::join!(a.stream.shutdown(), b.stream.shutdown());
    end_a.unwrap();
    end_b.unwrap();
    assert!(a.stream.read().await.unwrap().is_none());
    assert!(b.stream.read().await.unwrap().is_none());
    stop_a.send(()).unwrap();
    stop_b.send(()).unwrap();
    done_a.await.unwrap();
    done_b.await.unwrap();
    drop((a, b));
    tokio::join!(ca.closed(), cb.closed());
}

#[tokio::test]
async fn candidate_only_secrets_and_encrypted_receipts_gate_lan_promotion() {
    tokio::time::timeout(Duration::from_secs(15), exercise(true))
        .await
        .unwrap();
}

#[tokio::test]
async fn stale_cookie_and_reflected_receipt_leave_encrypted_relay_usable() {
    tokio::time::timeout(Duration::from_secs(15), exercise(false))
        .await
        .unwrap();
}
