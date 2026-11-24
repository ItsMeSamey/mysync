//! Pure owned-memory lifecycle tests; no TUN, socket, route, DNS or helper creation.
use super::*;
use centeral_sdk::protocol::{
    EventRecord, SessionPeerRecord, SessionRecord, SessionTransport, Target,
};
use centeral_sdk::vpn::{ExitDestinationPolicy, ExitNodeGrant, PROTOCOL};
use std::{
    collections::{BTreeMap, VecDeque},
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, atomic::AtomicBool},
    task::{Context, Poll},
};
use tokio::sync::oneshot;

fn fixture() -> (AdmittedVpnSession, SessionPeerRecord) {
    let peer = SessionPeerRecord {
        session_id: "direct-owned-session".into(),
        account_public_key: "ab".repeat(32),
        device_id: "cd".repeat(32),
        initiated_by_local: false,
    };
    let session = SessionRecord {
        id: peer.session_id.clone(),
        owner_app: "owned.network".into(),
        target: Target::Account {
            public_key: peer.account_public_key.clone(),
        },
        protocol: PROTOCOL.into(),
        transport: SessionTransport::Datagram,
        status: SessionStatus::Open,
        metadata: BTreeMap::new(),
        created_at: 1,
    };
    let grant = ExitNodeGrant {
        grant_id: "original-direct-grant".into(),
        account_public_key: peer.account_public_key.clone(),
        device_id: peer.device_id.clone(),
        expires_at_unix_seconds: u64::MAX,
        destination_policy: ExitDestinationPolicy::InternetOnly,
        dns_service: None,
    };
    let network = ExitNetwork {
        mtu: 1280,
        ipv4: Ipv4Addr::new(10, 4, 0, 2),
        ipv6: None,
        dns: vec![Ipv4Addr::new(1, 1, 1, 1).into()],
        dns_service: None,
    };
    (
        AdmittedVpnSession::admit("owned.network", &session, &peer, grant, network, now()).unwrap(),
        peer,
    )
}
fn packet(from_client: bool, marker: u8) -> Vec<u8> {
    let mut packet = vec![0; 28];
    packet[0] = 0x45;
    packet[3] = 28;
    packet[8] = 64;
    packet[9] = 17;
    packet[24..26].copy_from_slice(&8u16.to_be_bytes());
    packet[27] = marker;
    let client = [10, 4, 0, 2];
    let internet = [8, 8, 8, 8];
    packet[12..16].copy_from_slice(if from_client { &client } else { &internet });
    packet[16..20].copy_from_slice(if from_client { &internet } else { &client });
    packet
}
#[derive(Default)]
struct MemoryDevice {
    outgoing: Mutex<VecDeque<Vec<u8>>>,
    incoming: Mutex<Vec<Vec<u8>>>,
}
impl PacketDevice for MemoryDevice {
    fn poll_packet(&self, _: &mut Context<'_>, buffer: &mut [u8]) -> Poll<std::io::Result<usize>> {
        match self.outgoing.lock().unwrap().pop_front() {
            Some(packet) => {
                buffer[..packet.len()].copy_from_slice(&packet);
                Poll::Ready(Ok(packet.len()))
            }
            None => Poll::Pending,
        }
    }
    fn poll_send_packet(&self, _: &mut Context<'_>, packet: &[u8]) -> Poll<std::io::Result<usize>> {
        self.incoming.lock().unwrap().push(packet.to_vec());
        Poll::Ready(Ok(packet.len()))
    }
}
struct CurrentOwner;
impl PacketAuthority for CurrentOwner {
    async fn check(&self) -> Result<()> {
        Ok(())
    }
}
#[derive(Default)]
struct LaneTrace {
    batches: Mutex<Vec<Vec<Vec<u8>>>>,
    entered: AtomicBool,
    completed: AtomicU64,
    closed: AtomicBool,
}
struct MemoryLane {
    trace: Arc<LaneTrace>,
    replies: VecDeque<std::result::Result<Vec<Vec<u8>>, String>>,
    gate: Option<oneshot::Receiver<()>>,
    close_error: Option<String>,
}
impl PacketLane for MemoryLane {
    async fn exchange(
        &mut self,
        packets: Vec<Vec<u8>>,
    ) -> std::result::Result<Vec<Vec<u8>>, String> {
        self.trace.batches.lock().unwrap().push(packets);
        self.trace.entered.store(true, Ordering::SeqCst);
        if let Some(gate) = self.gate.take() {
            gate.await.map_err(|_| "owned exchange gate lost")?;
        }
        self.trace.completed.fetch_add(1, Ordering::SeqCst);
        self.trace.entered.store(false, Ordering::SeqCst);
        self.replies
            .pop_front()
            .expect("no unplanned second exchange")
    }
    async fn close(&mut self) -> std::result::Result<(), String> {
        assert!(
            !self.trace.entered.load(Ordering::SeqCst),
            "close must not cancel an entered exchange"
        );
        assert!(
            !self.trace.closed.swap(true, Ordering::SeqCst),
            "original lane closes once"
        );
        self.close_error.take().map_or(Ok(()), Err)
    }
}
async fn poll_once<F: Future>(mut future: Pin<&mut F>) -> Poll<F::Output> {
    std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
}
fn lane(replies: Vec<std::result::Result<Vec<Vec<u8>>, String>>) -> MemoryLane {
    MemoryLane {
        trace: Arc::new(LaneTrace::default()),
        replies: replies.into(),
        gate: None,
        close_error: None,
    }
}

#[test]
fn incoming_approval_carries_exact_original_grant_and_rejects_outgoing_peer() {
    let (lease, peer) = fixture();
    let approval = original_packet_approval(&"11".repeat(32), &lease, peer.clone()).unwrap();
    assert_eq!(&approval.grant, lease.grant());
    assert_eq!(&approval.network, lease.network());
    assert_eq!(approval.peer, peer);
    let mut outgoing = peer.clone();
    outgoing.initiated_by_local = true;
    assert!(original_packet_approval(&"11".repeat(32), &lease, outgoing).is_err());
    let mut replaced = peer;
    replaced.device_id = "ef".repeat(32);
    assert!(original_packet_approval(&"11".repeat(32), &lease, replaced).is_err());
}

#[test]
fn ready_cursor_handoff_preserves_the_first_following_ip_packet() {
    let (lease, peer) = fixture();
    let nonce = "44".repeat(16);
    let mut handshake =
        HostNegotiation::new(lease.network().clone(), lease.destination_policy()).unwrap();
    handshake
        .handle(Control::Hello {
            nonce: nonce.clone(),
            access: lease.destination_policy(),
        })
        .unwrap();
    let first_packet = lease
        .encode(&packet(true, 9), PacketDirection::FromClient, now())
        .unwrap();
    let events = vec![
        EventRecord {
            sequence: 7,
            created_at: 0,
            event: Event::SessionDatagram {
                session_id: peer.session_id.clone(),
                payload: Control::Ready {
                    nonce: nonce.clone(),
                }
                .encode()
                .unwrap(),
            },
        },
        EventRecord {
            sequence: 8,
            created_at: 0,
            event: Event::SessionDatagram {
                session_id: peer.session_id.clone(),
                payload: first_packet.clone(),
            },
        },
    ];
    let mut cursor = 6;
    let selected = next_setup_control(events.clone(), &peer.session_id, &mut cursor)
        .unwrap()
        .unwrap();
    assert!(matches!(
        handshake.handle(selected).unwrap(),
        Control::Established { .. }
    ));
    assert_eq!(cursor, 7);
    assert_eq!(handshake.established_nonce().unwrap(), nonce);
    let unread: Vec<_> = events
        .into_iter()
        .filter(|event| event.sequence > cursor)
        .collect();
    assert_eq!(unread.len(), 1);
    assert!(
        matches!(&unread[0].event, Event::SessionDatagram { payload, .. } if payload == &first_packet)
    );
}

#[tokio::test]
async fn stop_during_entered_exchange_waits_then_closes_without_tun_delivery() {
    let (lease, _) = fixture();
    let response = lease
        .encode(&packet(true, 1), PacketDirection::FromClient, now())
        .unwrap();
    let mut lane = lane(vec![Ok(vec![response])]);
    let (release, gate) = oneshot::channel();
    lane.gate = Some(gate);
    let trace = Arc::clone(&lane.trace);
    let device = MemoryDevice::default();
    let denied = AtomicU64::new(0);
    let (stop, mut stopped) = watch::channel(false);
    {
        let operation = forward_and_close(
            &device,
            &mut lane,
            &lease,
            &CurrentOwner,
            &mut stopped,
            &denied,
        );
        tokio::pin!(operation);
        assert!(poll_once(operation.as_mut()).await.is_pending());
        assert!(trace.entered.load(Ordering::SeqCst));
        stop.send_replace(true);
        assert!(
            poll_once(operation.as_mut()).await.is_pending(),
            "Stop must not drop the pending exchange"
        );
        assert!(!trace.closed.load(Ordering::SeqCst));
        release.send(()).unwrap();
        let (terminal, close) = tokio::time::timeout(Duration::from_secs(1), operation)
            .await
            .unwrap();
        assert!(terminal.is_ok());
        assert!(close.is_none());
    }
    assert_eq!(trace.completed.load(Ordering::SeqCst), 1);
    assert!(trace.closed.load(Ordering::SeqCst));
    assert!(device.incoming.lock().unwrap().is_empty());
    assert_eq!(trace.batches.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn exchange_failure_is_not_replayed_and_close_failure_is_retained() {
    let (lease, _) = fixture();
    let device = MemoryDevice::default();
    device.outgoing.lock().unwrap().push_back(packet(false, 5));
    let mut lane = lane(vec![Err("original uncertain exchange".into())]);
    lane.close_error = Some("original close not acknowledged".into());
    let (_stop, mut stopped) = watch::channel(false);
    let denied = AtomicU64::new(0);
    let (terminal, close) = tokio::time::timeout(
        Duration::from_secs(1),
        forward_and_close(
            &device,
            &mut lane,
            &lease,
            &CurrentOwner,
            &mut stopped,
            &denied,
        ),
    )
    .await
    .unwrap();
    assert!(matches!(
        terminal,
        Err(Error::Prerequisite(
            "Original incoming binary packet exchange failed"
        ))
    ));
    assert_eq!(close.as_deref(), Some("original close not acknowledged"));
    assert_eq!(lane.trace.batches.lock().unwrap().len(), 1);
    assert!(lane.trace.closed.load(Ordering::SeqCst));
    assert!(device.incoming.lock().unwrap().is_empty());
}

#[tokio::test]
async fn bounded_batches_preserve_order_and_forward_decoded_reply() {
    let (lease, _) = fixture();
    let device = MemoryDevice::default();
    for marker in 0..(MAX_PACKETS + 1) {
        device
            .outgoing
            .lock()
            .unwrap()
            .push_back(packet(false, marker as u8));
    }
    let received = packet(true, 99);
    let response = lease
        .encode(&received, PacketDirection::FromClient, now())
        .unwrap();
    let mut lane = lane(vec![
        Ok(vec![response]),
        Err("terminal test boundary".into()),
    ]);
    let (_stop, mut stopped) = watch::channel(false);
    let denied = AtomicU64::new(0);
    let (terminal, close) = tokio::time::timeout(
        Duration::from_secs(1),
        forward_and_close(
            &device,
            &mut lane,
            &lease,
            &CurrentOwner,
            &mut stopped,
            &denied,
        ),
    )
    .await
    .unwrap();
    assert!(terminal.is_err());
    assert!(close.is_none());
    let batches = lane.trace.batches.lock().unwrap();
    assert_eq!(
        batches.iter().map(Vec::len).collect::<Vec<_>>(),
        vec![MAX_PACKETS, 1]
    );
    let delivered: Vec<_> = batches
        .iter()
        .flatten()
        .map(|frame| {
            lease
                .decode(lease.session_id(), frame, PacketDirection::ToClient, now())
                .unwrap()[27]
        })
        .collect();
    assert_eq!(
        delivered,
        (0..(MAX_PACKETS + 1))
            .map(|value| value as u8)
            .collect::<Vec<_>>()
    );
    assert_eq!(*device.incoming.lock().unwrap(), vec![received]);
    assert_eq!(denied.load(Ordering::Relaxed), 0);
    assert!(lane.trace.closed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn revoked_admission_closes_without_starting_an_exchange() {
    let (mut lease, _) = fixture();
    lease.revoke();
    let device = MemoryDevice::default();
    let mut lane = lane(Vec::new());
    let (_stop, mut stopped) = watch::channel(false);
    let denied = AtomicU64::new(0);
    let (terminal, close) = forward_and_close(
        &device,
        &mut lane,
        &lease,
        &CurrentOwner,
        &mut stopped,
        &denied,
    )
    .await;
    assert!(matches!(
        terminal,
        Err(Error::Admission(centeral_sdk::vpn::VpnError::Revoked))
    ));
    assert!(close.is_none());
    assert!(lane.trace.batches.lock().unwrap().is_empty());
    assert!(lane.trace.closed.load(Ordering::SeqCst));
}

// 0 = genuinely pending; 1 = full packet; 2 = short write; 3 = actual error.
struct WriteDevice {
    state: AtomicU64,
    accepted: AtomicU64,
}
impl PacketDevice for WriteDevice {
    fn poll_packet(&self, _: &mut Context<'_>, _: &mut [u8]) -> Poll<std::io::Result<usize>> {
        Poll::Pending
    }
    fn poll_send_packet(&self, _: &mut Context<'_>, packet: &[u8]) -> Poll<std::io::Result<usize>> {
        match self.state.load(Ordering::SeqCst) {
            0 => Poll::Pending,
            1 => {
                self.accepted.fetch_add(1, Ordering::SeqCst);
                Poll::Ready(Ok(packet.len()))
            }
            2 => Poll::Ready(Ok(packet.len() - 1)),
            _ => Poll::Ready(Err(std::io::Error::other("original TUN write failure"))),
        }
    }
}
#[tokio::test]
async fn ready_tun_error_or_short_write_is_not_hidden_by_ready_stop() {
    let (stop, mut stopped) = watch::channel(true);
    for state in [2, 3] {
        let device = WriteDevice {
            state: AtomicU64::new(state),
            accepted: AtomicU64::new(0),
        };
        let result = settle_tun_write(&device, &[1, 2, 3], &mut stopped).await;
        match state {
            2 => assert!(matches!(
                result,
                Err(Error::Configuration(
                    "TUN did not accept the complete packet"
                ))
            )),
            _ => assert!(
                matches!(result, Err(Error::Io(error)) if error.to_string() == "original TUN write failure")
            ),
        }
        assert_eq!(device.accepted.load(Ordering::SeqCst), 0);
    }
    assert!(*stop.borrow());
}
#[tokio::test]
async fn genuinely_pending_tun_write_can_stop_without_claiming_delivery() {
    let device = WriteDevice {
        state: AtomicU64::new(0),
        accepted: AtomicU64::new(0),
    };
    let (stop, mut stopped) = watch::channel(false);
    let operation = settle_tun_write(&device, &[1, 2, 3], &mut stopped);
    tokio::pin!(operation);
    assert!(poll_once(operation.as_mut()).await.is_pending());
    stop.send_replace(true);
    assert!(
        !tokio::time::timeout(Duration::from_secs(1), operation)
            .await
            .unwrap()
            .unwrap()
    );
    assert_eq!(device.accepted.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn pending_tun_write_that_completes_with_stop_retains_actual_full_delivery() {
    let device = WriteDevice {
        state: AtomicU64::new(0),
        accepted: AtomicU64::new(0),
    };
    let (stop, mut stopped) = watch::channel(false);
    let operation = settle_tun_write(&device, &[1, 2, 3], &mut stopped);
    tokio::pin!(operation);
    assert!(poll_once(operation.as_mut()).await.is_pending());
    device.state.store(1, Ordering::SeqCst);
    stop.send_replace(true);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), operation)
            .await
            .unwrap()
            .unwrap()
    );
    assert_eq!(device.accepted.load(Ordering::SeqCst), 1);
}
