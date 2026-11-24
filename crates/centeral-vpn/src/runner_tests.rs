//! Staged owned Unix-socket tests with a mock backend. No TUN, nft, polkit or root operation.
use crate::protocol::*;
use crate::runner::*;
use std::collections::VecDeque;
use std::io;
use std::net::Ipv4Addr;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Notify, watch};
use tokio::time::{Duration, Instant, timeout};

struct Backend {
    fail_first_cleanup: bool,
    always_fail_cleanup: bool,
    fail_ipv6_activation: bool,
    shutdowns: Arc<AtomicUsize>,
    delivered: Arc<Notify>,
    return_policy_drop: bool,
    returned: Arc<Notify>,
}
struct Lease {
    offer: NetworkOffer,
    fail_first_cleanup: bool,
    always_fail_cleanup: bool,
    fail_ipv6_activation: bool,
    shutdowns: Arc<AtomicUsize>,
    delivered: Arc<Notify>,
    return_policy_drop: AtomicBool,
    returned: Arc<Notify>,
}
impl NetworkBackend for Backend {
    type Lease = Lease;
    fn max_lease_seconds(&self) -> u32 {
        600
    }
    async fn reserve(&mut self, user: InvokingUser, request: OpenRequest) -> ReserveResult<Lease> {
        ReserveResult::Reserved(Lease {
            offer: NetworkOffer {
                request_nonce: request.request_nonce,
                lease_id: LeaseId([9; 16]),
                invoking_uid: user.uid(),
                host: Ipv4Addr::new(100, 90, 0, 1),
                client: Ipv4Addr::new(100, 90, 0, 2),
                ipv6: request.ipv6.then_some(Ipv6Lease {
                    host: "fd12::1".parse().unwrap(),
                    client: "fd12::2".parse().unwrap(),
                }),
                mtu: request.mtu,
                dns: request.dns,
                dns_service: request.dns_service,
                access: request.access,
                lifetime_seconds: request.lifetime_seconds,
            },
            fail_first_cleanup: self.fail_first_cleanup,
            always_fail_cleanup: self.always_fail_cleanup,
            fail_ipv6_activation: self.fail_ipv6_activation,
            shutdowns: self.shutdowns.clone(),
            delivered: self.delivered.clone(),
            return_policy_drop: AtomicBool::new(self.return_policy_drop),
            returned: self.returned.clone(),
        })
    }
}
impl NetworkLease for Lease {
    fn offer(&self) -> &NetworkOffer {
        &self.offer
    }
    async fn activate(
        &mut self,
        stop: watch::Receiver<Option<FailureCode>>,
        deadline: Instant,
    ) -> Result<(), FailureCode> {
        if stop.borrow().is_some() || Instant::now() >= deadline {
            Err(FailureCode::Cancelled)
        } else if self.fail_ipv6_activation && self.offer.ipv6.is_some() {
            Err(FailureCode::SetupFailed)
        } else {
            Ok(())
        }
    }
    async fn recv(&self, bytes: &mut [u8]) -> io::Result<usize> {
        if self.return_policy_drop.swap(false, Ordering::SeqCst) {
            let mut response = packet([100, 90, 0, 2]);
            response[12..16].copy_from_slice(&[1, 1, 1, 1]);
            response[0] = 0x46;
            response[20..24].copy_from_slice(&[131, 3, 4, 0]);
            bytes[..response.len()].copy_from_slice(&response);
            self.returned.notify_one();
            Ok(response.len())
        } else {
            std::future::pending().await
        }
    }
    async fn send(&self, packet: &[u8]) -> io::Result<usize> {
        self.delivered.notify_one();
        Ok(packet.len())
    }
    async fn shutdown(&mut self) -> CleanupOutcome {
        let count = self.shutdowns.fetch_add(1, Ordering::SeqCst);
        let complete = !self.always_fail_cleanup && !(self.fail_first_cleanup && count == 0);
        CleanupOutcome {
            packet_workers_joined: true,
            tun_closed: true,
            owned_firewall_removed: complete,
            connected_route_absent: !(self.fail_ipv6_activation && count == 0),
            journal_finalized: complete && !(self.fail_ipv6_activation && count == 0),
        }
    }
}
struct Peer {
    socket: tokio::net::UnixStream,
    decoder: Decoder,
    pending: VecDeque<Frame>,
}
impl Peer {
    async fn send(&mut self, frame: Frame) {
        self.socket
            .write_all(&frame.encode().unwrap())
            .await
            .unwrap();
    }
    async fn receive(&mut self) -> Frame {
        loop {
            if let Some(frame) = self.pending.pop_front() {
                return frame;
            }
            let mut bytes = [0; MAX_PACKET + 8];
            let count = timeout(Duration::from_secs(3), self.socket.read(&mut bytes))
                .await
                .unwrap()
                .unwrap();
            assert_ne!(count, 0, "unexpected EOF before helper receipt");
            self.pending
                .extend(self.decoder.push(&bytes[..count]).unwrap());
        }
    }
    async fn start(&mut self, lifetime: u32) -> NetworkOffer {
        self.send(Frame::Client(ClientControl::Open(OpenRequest {
            request_nonce: [7; 16],
            access: Access::InternetOnly,
            mtu: 1280,
            lifetime_seconds: lifetime,
            ipv6: false,
            dns: vec![Ipv4Addr::new(1, 1, 1, 1).into()],
            dns_service: None,
        })))
        .await;
        let Frame::Helper(HelperControl::Offer(offer)) = self.receive().await else {
            panic!("missing Offer")
        };
        self.send(Frame::Client(ClientControl::Activate {
            lease_id: offer.lease_id,
        }))
        .await;
        assert!(matches!(
            self.receive().await,
            Frame::Helper(HelperControl::Ready { .. })
        ));
        offer
    }
}
fn setup(
    fail_first_cleanup: bool,
) -> (
    Backend,
    Peer,
    tokio::net::UnixStream,
    Arc<AtomicUsize>,
    Arc<Notify>,
) {
    let (socket, helper) = tokio::net::UnixStream::pair().unwrap();
    let shutdowns = Arc::new(AtomicUsize::new(0));
    let delivered = Arc::new(Notify::new());
    (
        Backend {
            fail_first_cleanup,
            always_fail_cleanup: false,
            fail_ipv6_activation: false,
            shutdowns: shutdowns.clone(),
            delivered: delivered.clone(),
            return_policy_drop: false,
            returned: Arc::new(Notify::new()),
        },
        Peer {
            socket,
            decoder: Decoder::default(),
            pending: VecDeque::new(),
        },
        helper,
        shutdowns,
        delivered,
    )
}
fn user() -> InvokingUser {
    InvokingUser::verified(0, 0, 1000, 1000, true).unwrap()
}
fn packet(destination: [u8; 4]) -> Vec<u8> {
    let mut packet = vec![0; 24];
    packet[0] = 0x45;
    packet[3] = 24;
    packet[8] = 64;
    packet[9] = 17;
    packet[12..16].copy_from_slice(&[100, 90, 0, 2]);
    packet[16..20].copy_from_slice(&destination);
    packet
}

#[tokio::test(flavor = "current_thread")]
async fn denied_packet_does_not_end_session_and_close_joins_both_io_owners() {
    tokio::task::LocalSet::new().run_until(async {
        let (backend, mut peer, socket, shutdowns, delivered) = setup(false);
        let helper = tokio::task::spawn_local(run(backend, socket, user(), Access::InternetOnly));
        let offer = peer.start(600).await;
        peer.send(Frame::Packet(packet([192, 168, 0, 1]))).await;
        peer.send(Frame::Packet(packet([1, 1, 1, 1]))).await;
        timeout(Duration::from_secs(2), delivered.notified()).await.unwrap();
        peer.send(Frame::Client(ClientControl::Close { lease_id: offer.lease_id })).await;
        assert!(matches!(peer.receive().await, Frame::Helper(HelperControl::Closed { outcome, .. }) if outcome.complete()));
        let result = helper.await.unwrap();
        assert_eq!(result.packet_drops, 1);
        assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
        assert!(result.reader_joined && result.writer_joined && result.closure_receipt_sent);
    }).await;
}

#[tokio::test(flavor = "current_thread")]
async fn cleanup_failure_keeps_same_owner_until_explicit_retry() {
    tokio::task::LocalSet::new().run_until(async {
        let (backend, mut peer, socket, shutdowns, _) = setup(true);
        let helper = tokio::task::spawn_local(run(backend, socket, user(), Access::InternetOnly));
        let offer = peer.start(600).await;
        peer.send(Frame::Client(ClientControl::Close { lease_id: offer.lease_id })).await;
        assert!(matches!(peer.receive().await, Frame::Helper(HelperControl::CleanupPending { .. })));
        assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
        peer.send(Frame::Client(ClientControl::RetryCleanup { lease_id: offer.lease_id })).await;
        assert!(matches!(peer.receive().await, Frame::Helper(HelperControl::Closed { outcome, .. }) if outcome.complete()));
        assert!(helper.await.unwrap().closure_receipt_sent);
        assert_eq!(shutdowns.load(Ordering::SeqCst), 2);
    }).await;
}

#[tokio::test(flavor = "current_thread")]
async fn owner_eof_before_open_never_reserves_or_activates() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (backend, mut peer, socket, shutdowns, _) = setup(false);
            let helper =
                tokio::task::spawn_local(run(backend, socket, user(), Access::InternetOnly));
            peer.socket.shutdown().await.unwrap();
            assert!(matches!(
                peer.receive().await,
                Frame::Helper(HelperControl::Failed { .. })
            ));
            let result = helper.await.unwrap();
            assert_eq!(shutdowns.load(Ordering::SeqCst), 0);
            assert!(result.reader_joined && result.writer_joined && result.cleanup.is_none());
            assert!(!result.closure_receipt_sent);
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn finite_lease_expiry_closes_without_another_request() {
    tokio::task::LocalSet::new().run_until(async {
        let (backend, mut peer, socket, shutdowns, _) = setup(false);
        let helper = tokio::task::spawn_local(run(backend, socket, user(), Access::InternetOnly));
        peer.start(1).await;
        assert!(matches!(peer.receive().await, Frame::Helper(HelperControl::Closed { outcome, .. }) if outcome.complete()));
        let result = helper.await.unwrap();
        assert!(matches!(result.terminal, Some(FailureCode::LeaseExpired)));
        assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
    }).await;
}

#[tokio::test(flavor = "current_thread")]
async fn policy_denied_return_packet_does_not_close_the_live_lease() {
    tokio::task::LocalSet::new().run_until(async {
        let (mut backend, mut peer, socket, shutdowns, delivered) = setup(false);
        backend.return_policy_drop = true;
        let returned = backend.returned.clone();
        let helper = tokio::task::spawn_local(run(backend, socket, user(), Access::InternetOnly));
        let offer = peer.start(600).await;
        timeout(Duration::from_secs(2), returned.notified()).await.unwrap();
        peer.send(Frame::Packet(packet([1, 1, 1, 1]))).await;
        timeout(Duration::from_secs(2), delivered.notified()).await.unwrap();
        peer.send(Frame::Client(ClientControl::Close { lease_id: offer.lease_id })).await;
        assert!(matches!(peer.receive().await, Frame::Helper(HelperControl::Closed { outcome, .. }) if outcome.complete()));
        let result = helper.await.unwrap();
        assert_eq!(result.packet_drops, 1);
        assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
    }).await;
}

#[tokio::test(flavor = "current_thread")]
async fn wrong_lease_retry_ends_invalid_channel_after_one_final_cleanup_attempt() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (mut backend, mut peer, socket, shutdowns, _) = setup(false);
            backend.always_fail_cleanup = true;
            let helper =
                tokio::task::spawn_local(run(backend, socket, user(), Access::InternetOnly));
            let offer = peer.start(600).await;
            peer.send(Frame::Client(ClientControl::Close {
                lease_id: offer.lease_id,
            }))
            .await;
            assert!(matches!(
                peer.receive().await,
                Frame::Helper(HelperControl::CleanupPending { .. })
            ));
            peer.send(Frame::Client(ClientControl::RetryCleanup {
                lease_id: LeaseId([8; 16]),
            }))
            .await;
            assert!(matches!(
                peer.receive().await,
                Frame::Helper(HelperControl::CleanupPending { .. })
            ));
            let result = timeout(Duration::from_secs(2), helper)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(result.terminal, Some(FailureCode::InvalidRequest)));
            assert!(result.reader_joined && result.writer_joined && !result.closure_receipt_sent);
            assert_eq!(shutdowns.load(Ordering::SeqCst), 2);
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn eof_during_cleanup_has_one_explicit_final_retry_not_a_task_timing_loop() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let (mut backend, mut peer, socket, shutdowns, _) = setup(false);
            backend.always_fail_cleanup = true;
            let helper =
                tokio::task::spawn_local(run(backend, socket, user(), Access::InternetOnly));
            let offer = peer.start(600).await;
            peer.send(Frame::Client(ClientControl::Close {
                lease_id: offer.lease_id,
            }))
            .await;
            assert!(matches!(
                peer.receive().await,
                Frame::Helper(HelperControl::CleanupPending { .. })
            ));
            peer.socket.shutdown().await.unwrap();
            assert!(matches!(
                peer.receive().await,
                Frame::Helper(HelperControl::CleanupPending { .. })
            ));
            let result = timeout(Duration::from_secs(2), helper)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                result.terminal,
                Some(FailureCode::OwnerDisconnected)
            ));
            assert!(result.reader_joined && result.writer_joined && !result.closure_receipt_sent);
            assert_eq!(shutdowns.load(Ordering::SeqCst), 2);
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn failed_second_family_retains_original_helper_lease_until_cleanup_retry() {
    // Actual framed runner and joined I/O owners; mock backend represents second-family setup debt.
    // No TUN/route/firewall is created, so this does not qualify native IPv6 rollback.
    tokio::task::LocalSet::new().run_until(async {
        let (mut backend, mut peer, socket, shutdowns, _) = setup(false);
        backend.fail_ipv6_activation = true;
        let helper = tokio::task::spawn_local(run(backend, socket, user(), Access::InternetOnly));
        let open=OpenRequest {request_nonce:[7;16],access:Access::InternetOnly,mtu:1280,
            lifetime_seconds:600,ipv6:true,dns:vec!["1.1.1.1".parse().unwrap()],dns_service:None};
        peer.send(Frame::Client(ClientControl::Open(open.clone()))).await;
        let Frame::Helper(HelperControl::Offer(offer))=peer.receive().await else {panic!("missing original offer")};
        offer.validate(&open,1000).unwrap();
        peer.send(Frame::Client(ClientControl::Activate {lease_id:offer.lease_id})).await;
        assert!(matches!(peer.receive().await, Frame::Helper(HelperControl::CleanupPending {lease_id,outcome})
            if lease_id==offer.lease_id && !outcome.connected_route_absent && !outcome.complete()));
        assert_eq!(shutdowns.load(Ordering::SeqCst),1);
        assert!(!helper.is_finished(), "uncertain second family retains the same lease owner");
        peer.send(Frame::Client(ClientControl::RetryCleanup {lease_id:offer.lease_id})).await;
        assert!(matches!(peer.receive().await,Frame::Helper(HelperControl::Closed {lease_id,outcome})
            if lease_id==offer.lease_id && outcome.complete()));
        let result=timeout(Duration::from_secs(2),helper).await.unwrap().unwrap();
        assert!(result.reader_joined && result.writer_joined && result.closure_receipt_sent);
        assert!(matches!(result.terminal,Some(FailureCode::SetupFailed)));
        assert_eq!(shutdowns.load(Ordering::SeqCst),2);
    }).await;
}
