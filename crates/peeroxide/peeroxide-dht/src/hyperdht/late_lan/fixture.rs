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

pub(super) struct Gate {
    pub(super) fresh_listeners: Option<[SocketAddr; 2]>,
    entered: tokio::sync::watch::Sender<bool>,
    released: tokio::sync::watch::Sender<bool>,
}
impl Gate {
    pub(super) async fn pause(&self) {
        self.entered.send_replace(true);
        self.released.subscribe().wait_for(|v| *v).await.unwrap();
    }
}

/// Controls candidate proof timing and owns the two fixture forwarding-task completion signals.
pub struct OwnedProofGate {
    gate: Arc<Gate>,
    finish: Vec<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
}
impl OwnedProofGate {
    /// Wait until either staged peer reaches its candidate transmission gate.
    pub async fn wait_at_proof(&self) {
        self.gate
            .entered
            .subscribe()
            .wait_for(|v| *v)
            .await
            .unwrap();
    }
    /// Allow both peers to transmit their candidate proofs, including peers arriving later.
    pub fn release(&self) {
        self.gate.released.send_replace(true);
    }
    /// Release the proof gate, signal the forwarding tasks to stop, and await both task exits.
    pub async fn close(self) {
        self.release();
        for (stop, done) in self.finish {
            let _ = stop.send(());
            // A dropped PeerConnection aborts its actual relay owner and thus
            // drops done's sender. Either terminal path releases the forwarding leg.
            let _ = done.await;
        }
    }
}

pub(super) fn select(
    t: &LanTranscript,
    bound: SocketAddr,
    requested: Option<(SocketAddr, SocketAddr)>,
) -> Option<((SocketAddr, SocketAddr), LocalCandidateEvidence)> {
    if !bound.is_ipv4()
        || !bound.ip().is_loopback()
        || t.local.addresses.len() != 1
        || t.peer.addresses.len() != 1
    {
        return None;
    }
    let address = |a: &Ipv4Peer| Some(SocketAddr::new(a.host.parse().ok()?, a.port));
    let local = address(&t.local.addresses[0])?;
    let remote = address(&t.peer.addresses[0])?;
    if local != bound
        || local == remote
        || remote.ip() != local.ip()
        || requested.is_some_and(|p| p != (local, remote))
    {
        return None;
    }
    Some((
        (local, remote),
        LocalCandidateEvidence {
            endpoint: remote,
            local_address: std::net::Ipv4Addr::LOCALHOST,
            netmask: "255.0.0.0".parse().ok()?,
            prefix_len: 8,
            interface_index: None,
        },
    ))
}
async fn listener(handle: &HyperDhtHandle) -> SocketAddr {
    let addr = handle
        .dht
        .listen_socket()
        .await
        .unwrap()
        .unwrap()
        .local_addr()
        .await
        .unwrap();
    assert_eq!(addr.ip(), IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
    addr
}
fn relay_owner(
    leg: UdxStream,
    socket: UdxSocket,
) -> (JoinHandle<()>, (oneshot::Sender<()>, oneshot::Receiver<()>)) {
    let (stop, stopped) = oneshot::channel();
    let (done, finished) = oneshot::channel();
    (
        tokio::spawn(async move {
            let _ = stopped.await;
            let _ = leg.destroy().await;
            let _ = socket.close().await;
            let _ = done.send(());
        }),
        (stop, finished),
    )
}

/// Connect two supplied Noise identities over an owned loopback relay using their DHT listeners for candidate traffic.
pub async fn owned_relay_pair(
    ka: crate::noise::Keypair,
    kb: crate::noise::Keypair,
    dht_a: &HyperDhtHandle,
    dht_b: &HyperDhtHandle,
) -> (PeerConnection, PeerConnection, OwnedProofGate) {
    pair(ka, kb, dht_a, dht_b, None, false).await
}

/// Construct an owned pair with no original IPv4 candidates and distinct live listener sockets.
pub async fn owned_fresh_relay_pair(
    ka: crate::noise::Keypair,
    kb: crate::noise::Keypair,
    dht_a: &HyperDhtHandle,
    dht_b: &HyperDhtHandle,
    responder_shares: bool,
    stale_rankable: bool,
) -> (PeerConnection, PeerConnection, OwnedProofGate) {
    pair(ka, kb, dht_a, dht_b, Some(responder_shares), stale_rankable).await
}

async fn pair(
    ka: crate::noise::Keypair,
    kb: crate::noise::Keypair,
    dht_a: &HyperDhtHandle,
    dht_b: &HyperDhtHandle,
    fresh: Option<bool>,
    stale_rankable: bool,
) -> (PeerConnection, PeerConnection, OwnedProofGate) {
    let rt = UdxRuntime::new().unwrap();
    let relay = UdxRuntime::new().unwrap();
    let (old_a, oa) = endpoint(&rt).await;
    let (old_b, ob) = endpoint(&rt).await;
    let la = listener(dht_a).await;
    let lb = listener(dht_b).await;
    assert_ne!(la, lb);
    let (fsa, fa) = endpoint(&relay).await;
    let (fsb, fb) = endpoint(&relay).await;
    let mut ia = NoiseWrap::new_initiator(ka, kb.public_key);
    let mut ib = NoiseWrap::new_responder(kb);
    let mut local_a = advert(la, 1);
    let mut local_b = advert(lb, 2);
    if stale_rankable {
        local_b = advert(ob, 2);
    } else if fresh.is_some() {
        local_a.addresses4.clear();
        local_b.addresses4.clear();
    }
    ib.recv(&ia.send(&local_a).unwrap()).unwrap();
    ia.recv(&ib.send(&local_b).unwrap()).unwrap();
    let na = ia.finalize().unwrap();
    let mut nb = ib.finalize().unwrap();
    Arc::make_mut(nb.lan.as_mut().unwrap()).responder_shares = fresh.unwrap_or(false);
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
    let (ta, finish_a) = relay_owner(lega, fsa);
    let (tb, finish_b) = relay_owner(legb, fsb);
    let mut a =
        PeerConnection::with_remote_addr(sa.unwrap(), na.remote_public_key, fa, old_a, Some(ta));
    let mut b =
        PeerConnection::with_remote_addr(sb.unwrap(), nb.remote_public_key, fb, old_b, Some(tb));
    let gate = Arc::new(Gate {
        fresh_listeners: fresh.map(|_| [la, lb]),
        entered: tokio::sync::watch::channel(false).0,
        released: tokio::sync::watch::channel(false).0,
    });
    for (conn, noise, id, handle) in [(&mut a, &na, 1, dht_a), (&mut b, &nb, 2, dht_b)] {
        let role = if id == 1 {
            Disclosure::Initiator {
                local_connection: true,
            }
        } else {
            Disclosure::Responder
        };
        let Some(mut session) = Session::new(conn, noise, id, handle, role) else {
            assert!(id == 2 && fresh == Some(false));
            continue;
        };
        Arc::get_mut(&mut Arc::get_mut(&mut session).unwrap().owner)
            .unwrap()
            .gate = Some(gate.clone());
        conn.late_lan = Some(session);
    }
    (
        a,
        b,
        OwnedProofGate {
            gate,
            finish: vec![finish_a, finish_b],
        },
    )
}
