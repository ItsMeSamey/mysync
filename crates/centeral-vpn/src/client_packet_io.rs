//! One retained binary consumer for the already established client session.
//! This owns neither session authority nor route cleanup.
use super::*;
use centeral_sdk::vpn_packet_lane::{
    MAX_PACKETS, MAX_WAIT_MS, VERSION, VpnPacketBinding, VpnPacketLane,
};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::mpsc;

const QUEUE_PACKETS: usize = MAX_PACKETS;

fn binding(
    intent: &Intent,
    peer: &SessionPeerRecord,
    negotiation: &ClientNegotiation,
    cursor: u64,
    codec: &Codec,
) -> Result<VpnPacketBinding> {
    if !intent.request.matches(peer, &peer.session_id) {
        return Err(Failure::PeerChanged);
    }
    let Control::Ready { nonce } = negotiation.ready().map_err(|_| Failure::Protocol)? else {
        return Err(Failure::Protocol);
    };
    let binding = VpnPacketBinding {
        version: VERSION,
        account_public_key: intent.request.own_account.to_ascii_lowercase(),
        operation: intent.operation.clone(),
        session_id: peer.session_id.clone(),
        peer_account: peer.account_public_key.clone(),
        peer_device: peer.device_id.clone(),
        network: codec.network.clone(),
        access: intent.request.access,
        handshake_nonce: nonce,
        after_sequence: cursor,
    };
    binding.validate().map_err(|_| Failure::Protocol)?;
    Ok(binding)
}

trait PacketLane: Send + 'static {
    fn exchange(
        &mut self,
        packets: Vec<Vec<u8>>,
        wait_ms: u16,
    ) -> impl Future<Output = Result<Vec<Vec<u8>>>> + Send;
    fn close(&mut self) -> impl Future<Output = Result<()>> + Send;
}
impl PacketLane for VpnPacketLane {
    async fn exchange(&mut self, packets: Vec<Vec<u8>>, wait_ms: u16) -> Result<Vec<Vec<u8>>> {
        VpnPacketLane::exchange(self, packets, wait_ms)
            .await
            .map_err(|_| Failure::Provider)
    }
    async fn close(&mut self) -> Result<()> {
        VpnPacketLane::close(self)
            .await
            .map_err(|_| Failure::Provider)
    }
}

struct Queues {
    outgoing: mpsc::Receiver<Vec<u8>>,
    incoming: mpsc::Sender<Vec<u8>>,
}
struct Signals {
    finish: watch::Receiver<bool>,
    fault: watch::Sender<Option<Failure>>,
    drops: Arc<AtomicU64>,
}
struct WorkerReport {
    closed: bool,
    failed: bool,
}

async fn worker<P: PacketLane>(mut lane: P, queues: Queues, signals: Signals) -> WorkerReport {
    let Queues {
        mut outgoing,
        incoming,
    } = queues;
    let Signals {
        mut finish,
        fault,
        drops,
    } = signals;
    let mut failed = false;
    'exchange: loop {
        if revoked(&finish) {
            break;
        }
        let mut batch = Vec::with_capacity(MAX_PACKETS);
        while batch.len() < MAX_PACKETS {
            match outgoing.try_recv() {
                Ok(packet) => batch.push(packet),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => break,
            }
        }
        if revoked(&finish) {
            drops.fetch_add(batch.len() as u64, Ordering::Relaxed);
            break;
        }
        let wait_ms = if batch.is_empty() { MAX_WAIT_MS } else { 0 };
        // Never select Stop against this future: retain the exact entered exchange
        // through partial writes and its bounded SDK result. An uncertain result
        // poisons this lane and is never retried on another connection.
        let packets = match lane.exchange(batch, wait_ms).await {
            Ok(packets) => packets,
            Err(error) => {
                let _ = fault.send_replace(Some(error));
                failed = true;
                break;
            }
        };
        let count = packets.len();
        for (index, packet) in packets.into_iter().enumerate() {
            if revoked(&finish) {
                drops.fetch_add((count - index) as u64, Ordering::Relaxed);
                break 'exchange;
            }
            let permit = tokio::select! {
                biased;
                _ = finish.changed() => {
                    drops.fetch_add((count - index) as u64, Ordering::Relaxed);
                    break 'exchange;
                }
                permit = incoming.reserve() => match permit {
                    Ok(permit) => permit,
                    Err(_) => {
                        drops.fetch_add((count - index) as u64, Ordering::Relaxed);
                        let _ = fault.send_replace(Some(Failure::Backend));
                        failed = true;
                        break 'exchange;
                    }
                },
            };
            permit.send(packet);
        }
    }
    // Reject new queue admission, then account for every accepted but unentered
    // packet. Packets in a failed exchange have unknown delivery, recorded as a
    // failure above, and are deliberately not replayed or claimed as delivered.
    outgoing.close();
    while outgoing.recv().await.is_some() {
        drops.fetch_add(1, Ordering::Relaxed);
    }
    let closed = lane.close().await.is_ok();
    if !closed {
        failed = true;
        let _ = fault.send_replace(Some(Failure::Provider));
    }
    // Dropping a poisoned connection releases only this local consumer. `closed`
    // remains false without actual ACK+EOF; session/routes retain their owners.
    WorkerReport { closed, failed }
}

struct WriteSettlement {
    terminal: Option<Failure>,
    delivered: bool,
}

async fn retained_write<W, S, F>(
    write: W,
    expected: usize,
    interruption: S,
    stop_packets: F,
) -> WriteSettlement
where
    W: Future<Output = io::Result<usize>>,
    S: Future<Output = Failure>,
    F: FnOnce(),
{
    tokio::pin!(write);
    let (result, terminal) = tokio::select! {
        // A write that is already ready must retain its actual result even when
        // Stop is also ready. Never replace an entered write after interruption.
        biased;
        result = &mut write => (result, None),
        terminal = interruption => {
            stop_packets();
            (write.await, Some(terminal))
        },
    };
    if matches!(result, Ok(count) if count == expected) {
        WriteSettlement {
            terminal,
            delivered: true,
        }
    } else {
        // NotConnected also denotes preexisting admission loss in the concrete
        // backend; it cannot prove this write was intentionally cancelled.
        WriteSettlement {
            terminal: Some(Failure::Backend),
            delivered: false,
        }
    }
}

pub(super) async fn pump<L: ClientNetworkLease, J: AdmissionJournal>(
    owner: &mut Cleanup<L, J>,
    peer: &SessionPeerRecord,
    negotiation: ClientNegotiation,
    cursor: u64,
    codec: Codec,
    stop: StopContext,
    status: &watch::Sender<Status>,
) -> Result<()> {
    let binding = binding(&owner.intent, peer, &negotiation, cursor, &codec)?;
    // Connect through the same pinned Client. No endpoint discovery, packet JSON
    // fallback, or second event reader is admitted after the Established cursor.
    #[cfg(windows)]
    let original = binding.clone();
    let lane = owner
        .provider
        .connect_vpn_packet_lane(binding)
        .await
        .map_err(|_| Failure::Provider)?;
    #[cfg(windows)]
    let lane = {
        let activation =
            windows::WindowsForwardingActivation::new(owner.provider.clone(), original);
        let lease = owner.lease.as_ref().expect("acquired network lease");
        match lease.windows_packet_forwarder(&activation) {
            Ok(Some(sender)) => {
                let lane = windows::EstablishedWindowsPacketLane::new(activation, lane);
                return windows::forward(owner, sender, lane, stop, status).await;
            }
            Ok(None) => lane,
            Err(_) => {
                lease.stop_packets();
                let mut lane = lane;
                owner.outcome.packet_lane_closed = lane.close().await.is_ok();
                owner.outcome.io_worker_failed = true;
                return Err(Failure::Backend);
            }
        }
    };
    if !stop.requested() {
        status.send_replace(Status::Connected);
    }
    let (finish_tx, finish_rx) = watch::channel(stop.requested());
    let (fault_tx, mut fault_rx) = watch::channel(None);
    let (incoming_tx, mut incoming_rx) = mpsc::channel(QUEUE_PACKETS);
    let (outgoing_tx, outgoing_rx) = mpsc::channel(QUEUE_PACKETS);
    let drops = Arc::new(AtomicU64::new(0));
    owner.outcome.io_workers_joined = false;
    let task = tokio::spawn(worker(
        lane,
        Queues {
            outgoing: outgoing_rx,
            incoming: incoming_tx,
        },
        Signals {
            finish: finish_rx,
            fault: fault_tx,
            drops: drops.clone(),
        },
    ));
    let lease = owner.lease.as_ref().expect("ready lease");
    let mut bytes = vec![0; usize::from(codec.network.mtu) + 1];
    let mut outgoing_permit = None;
    let mut backend_write_failed = false;
    let terminal = loop {
        if stop.requested() {
            break stop.failure();
        }
        if let Some(error) = *fault_rx.borrow_and_update() {
            break error;
        }
        tokio::select! {
            _ = stop.clone().cancelled() => break stop.failure(),
            changed = fault_rx.changed() => {
                if changed.is_err() { break Failure::Provider; }
            },
            packet = incoming_rx.recv() => {
                let Some(frame) = packet else { break Failure::Provider; };
                match codec.decode(&frame) {
                    Ok(packet) => {
                        let interruption = async {
                            tokio::select! {
                                biased;
                                _ = stop.clone().cancelled() => stop.failure(),
                                _ = fault_rx.changed() => (*fault_rx.borrow()).unwrap_or(Failure::Provider),
                            }
                        };
                        let settlement = retained_write(lease.send(packet), packet.len(), interruption, || {
                            lease.stop_packets();
                            finish_tx.send_replace(true);
                        }).await;
                        if !settlement.delivered {
                            backend_write_failed = true;
                            drops.fetch_add(1, Ordering::Relaxed);
                        }
                        if let Some(error) = settlement.terminal { break error; }
                    }
                    Err(Failure::PolicyDrop) => { drops.fetch_add(1, Ordering::Relaxed); }
                    Err(error) => break error,
                }
            },
            permit = outgoing_tx.clone().reserve_owned(), if outgoing_permit.is_none() => {
                match permit {
                    Ok(permit) => outgoing_permit = Some(permit),
                    Err(_) => break Failure::Provider,
                }
            },
            packet = lease.recv(&mut bytes), if outgoing_permit.is_some() => {
                match packet {
                    Ok(count) if count <= usize::from(codec.network.mtu) => match codec.encode(&bytes[..count]) {
                        Ok(frame) => { outgoing_permit.take().expect("reserved before TUN read").send(frame); }
                        Err(Failure::PolicyDrop) => { drops.fetch_add(1, Ordering::Relaxed); }
                        Err(error) => break error,
                    },
                    _ => break Failure::Backend,
                }
            },
        }
    };
    lease.stop_packets();
    finish_tx.send_replace(true);
    drop(outgoing_permit);
    drop(outgoing_tx);
    let joined = task.await;
    owner.outcome.io_workers_joined = true;
    let (closed, failed) = match joined {
        Ok(report) => (report.closed, report.failed),
        Err(_) => (false, true),
    };
    owner.outcome.packet_lane_closed = closed;
    owner.outcome.io_worker_failed |= failed || backend_write_failed;
    while incoming_rx.try_recv().is_ok() {
        drops.fetch_add(1, Ordering::Relaxed);
    }
    owner.outcome.dropped_packets += drops.load(Ordering::Relaxed);
    Err(terminal_after_join(
        terminal,
        owner.outcome.io_worker_failed,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::{Semaphore, oneshot};

    struct Exchange {
        packets: Vec<Vec<u8>>,
        wait_ms: u16,
        reply: oneshot::Sender<Result<Vec<Vec<u8>>>>,
    }
    struct FakeLane {
        exchanges: mpsc::Sender<Exchange>,
        closes: mpsc::Sender<oneshot::Sender<Result<()>>>,
        // Models absent peer replies: a waiting exchange cannot make progress
        // until this gate opens. Nonwaiting batches do not acquire this permit.
        no_reply: Option<Arc<Semaphore>>,
        waiting: watch::Sender<bool>,
    }
    impl PacketLane for FakeLane {
        async fn exchange(&mut self, packets: Vec<Vec<u8>>, wait_ms: u16) -> Result<Vec<Vec<u8>>> {
            if wait_ms != 0
                && let Some(gate) = &self.no_reply
            {
                self.waiting.send_replace(true);
                gate.acquire()
                    .await
                    .map_err(|_| Failure::Provider)?
                    .forget();
            }
            let (reply, result) = oneshot::channel();
            self.exchanges
                .send(Exchange {
                    packets,
                    wait_ms,
                    reply,
                })
                .await
                .map_err(|_| Failure::Provider)?;
            result.await.map_err(|_| Failure::Provider)?
        }
        async fn close(&mut self) -> Result<()> {
            let (reply, result) = oneshot::channel();
            self.closes
                .send(reply)
                .await
                .map_err(|_| Failure::Provider)?;
            result.await.map_err(|_| Failure::Provider)?
        }
    }
    struct Harness {
        outgoing: mpsc::Sender<Vec<u8>>,
        incoming: mpsc::Receiver<Vec<u8>>,
        exchanges: mpsc::Receiver<Exchange>,
        closes: mpsc::Receiver<oneshot::Sender<Result<()>>>,
        finish: watch::Sender<bool>,
        fault: watch::Receiver<Option<Failure>>,
        waiting: watch::Receiver<bool>,
        drops: Arc<AtomicU64>,
        task: tokio::task::JoinHandle<WorkerReport>,
    }
    impl Harness {
        fn new(incoming_capacity: usize, no_reply: Option<Arc<Semaphore>>) -> Self {
            let (outgoing, input) = mpsc::channel(QUEUE_PACKETS);
            let (output, incoming) = mpsc::channel(incoming_capacity);
            let (calls, exchanges) = mpsc::channel(1);
            let (close_calls, closes) = mpsc::channel(1);
            let (finish, finish_rx) = watch::channel(false);
            let (fault_tx, fault) = watch::channel(None);
            let (waiting_tx, waiting) = watch::channel(false);
            let drops = Arc::new(AtomicU64::new(0));
            let task = tokio::spawn(worker(
                FakeLane {
                    exchanges: calls,
                    closes: close_calls,
                    no_reply,
                    waiting: waiting_tx,
                },
                Queues {
                    outgoing: input,
                    incoming: output,
                },
                Signals {
                    finish: finish_rx,
                    fault: fault_tx,
                    drops: drops.clone(),
                },
            ));
            Self {
                outgoing,
                incoming,
                exchanges,
                closes,
                finish,
                fault,
                waiting,
                drops,
                task,
            }
        }
    }

    #[tokio::test]
    async fn multiple_batches_progress_without_peer_reply_and_idle_exchange_is_joined_on_stop() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let no_reply = Arc::new(Semaphore::new(0));
            let mut h = Harness::new(QUEUE_PACKETS, Some(no_reply.clone()));
            // The worker cannot run until the first receive yields. Fill the real
            // bounded FIFO, then refill while its first entered exchange is held.
            for n in 0..MAX_PACKETS {
                h.outgoing.try_send(vec![n as u8]).unwrap();
            }
            let first = h.exchanges.recv().await.unwrap();
            assert_eq!(
                first.packets,
                (0..MAX_PACKETS).map(|n| vec![n as u8]).collect::<Vec<_>>()
            );
            assert_eq!(first.wait_ms, 0);
            for n in MAX_PACKETS..2 * MAX_PACKETS {
                h.outgoing.try_send(vec![n as u8]).unwrap();
            }
            first.reply.send(Ok(Vec::new())).unwrap();
            // If active batches waited for a peer response this receive cannot
            // complete: no_reply remains closed through BOTH actual exchanges.
            let second = h.exchanges.recv().await.unwrap();
            assert_eq!(
                second.packets,
                (MAX_PACKETS..2 * MAX_PACKETS)
                    .map(|n| vec![n as u8])
                    .collect::<Vec<_>>()
            );
            second.reply.send(Ok(Vec::new())).unwrap();
            h.waiting.changed().await.unwrap();
            assert!(!h.task.is_finished());
            assert!(h.exchanges.try_recv().is_err());
            h.finish.send_replace(true);
            drop(h.outgoing);
            // Stop cannot discard the original idle exchange. Let that exact
            // entered mock I/O finish, then separately acknowledge its close.
            no_reply.add_permits(1);
            let idle = h.exchanges.recv().await.unwrap();
            assert!(idle.packets.is_empty());
            assert_eq!(idle.wait_ms, MAX_WAIT_MS);
            idle.reply.send(Ok(Vec::new())).unwrap();
            let close = h.closes.recv().await.unwrap();
            assert!(!h.task.is_finished());
            close.send(Ok(())).unwrap();
            let report = h.task.await.unwrap();
            assert!(report.closed && !report.failed);
            assert_eq!(h.drops.load(Ordering::Relaxed), 0);
        })
        .await
        .expect("worker progress and retained close must be finite");
    }

    #[tokio::test]
    async fn failed_entered_exchange_is_never_replayed_and_failed_close_is_not_success() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut h = Harness::new(QUEUE_PACKETS, None);
            h.outgoing.try_send(vec![1]).unwrap();
            let exchange = h.exchanges.recv().await.unwrap();
            assert_eq!(exchange.packets, vec![vec![1]]);
            // These remain queued and must be accounted after the first result
            // becomes uncertain; they must never enter a replacement exchange.
            h.outgoing.try_send(vec![2]).unwrap();
            exchange.reply.send(Err(Failure::Provider)).unwrap();
            h.fault.changed().await.unwrap();
            drop(h.outgoing);
            let close = h.closes.recv().await.unwrap();
            close.send(Err(Failure::Provider)).unwrap();
            let report = h.task.await.unwrap();
            assert!(!report.closed && report.failed);
            assert_eq!(*h.fault.borrow(), Some(Failure::Provider));
            assert_eq!(h.drops.load(Ordering::Relaxed), 1);
            assert!(h.exchanges.recv().await.is_none());
        })
        .await
        .expect("failed exchange must join without replay");
    }

    #[tokio::test]
    async fn stop_unblocks_full_incoming_fifo_and_waits_original_outgoing_permit() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut h = Harness::new(1, None);
            let permit = h.outgoing.clone().reserve_owned().await.unwrap();
            let exchange = h.exchanges.recv().await.unwrap();
            exchange
                .reply
                .send(Ok(vec![vec![1], vec![2], vec![3]]))
                .unwrap();
            // First item is retained; the worker must wait on capacity for the
            // second rather than discard it through try_send overflow.
            while h.incoming.is_empty() {
                tokio::task::yield_now().await;
            }
            h.finish.send_replace(true);
            tokio::task::yield_now().await;
            assert!(h.closes.try_recv().is_err());
            // An owned permit survives receiver.close(). Its packet must be
            // drained and counted before the original lane can close.
            permit.send(vec![9]);
            drop(h.outgoing);
            let close = h.closes.recv().await.unwrap();
            close.send(Ok(())).unwrap();
            let report = h.task.await.unwrap();
            assert!(report.closed && !report.failed);
            assert_eq!(h.incoming.recv().await, Some(vec![1]));
            assert_eq!(h.drops.load(Ordering::Relaxed), 3);
        })
        .await
        .expect("bounded queues and retained permit must settle");
    }

    #[tokio::test]
    async fn interrupted_backend_write_is_joined_and_errors_or_short_writes_remain_failures() {
        tokio::time::timeout(Duration::from_secs(5), async {
            for (completion, interrupt, expected) in [
                (
                    Err(io::Error::from(io::ErrorKind::BrokenPipe)),
                    Failure::Cancelled,
                    Failure::Backend,
                ),
                (
                    Err(io::Error::from(io::ErrorKind::NotConnected)),
                    Failure::Cancelled,
                    Failure::Backend,
                ),
                (Ok(2), Failure::Cancelled, Failure::Backend),
                (Ok(4), Failure::Cancelled, Failure::Cancelled),
                (
                    Err(io::Error::from(io::ErrorKind::BrokenPipe)),
                    Failure::Provider,
                    Failure::Backend,
                ),
                (Ok(2), Failure::Provider, Failure::Backend),
            ] {
                let (entered, started) = oneshot::channel();
                let (complete, result) = oneshot::channel();
                let (interrupt_tx, interruption) = oneshot::channel();
                let (stopped, stopped_rx) = oneshot::channel();
                let write = async move {
                    entered.send(()).unwrap();
                    result.await.unwrap()
                };
                let task = tokio::spawn(retained_write(
                    write,
                    4,
                    async move { interruption.await.unwrap() },
                    move || {
                        stopped.send(()).unwrap();
                    },
                ));
                started.await.unwrap();
                interrupt_tx.send(interrupt).unwrap();
                stopped_rx.await.unwrap();
                assert!(
                    !task.is_finished(),
                    "Stop cannot discard the pending original write"
                );
                complete.send(completion).unwrap();
                let settlement = task.await.unwrap();
                assert_eq!(settlement.terminal, Some(expected));
                assert_eq!(settlement.delivered, expected == Failure::Cancelled);
            }
        })
        .await
        .expect("retained write races must settle after actual completion");
    }

    #[tokio::test]
    async fn already_ready_backend_failure_wins_a_simultaneously_ready_stop() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let stopped = std::sync::atomic::AtomicBool::new(false);
            let settlement = retained_write(
                std::future::ready(Err(io::Error::from(io::ErrorKind::BrokenPipe))),
                4,
                std::future::ready(Failure::Cancelled),
                || {
                    stopped.store(true, Ordering::Relaxed);
                },
            )
            .await;
            assert_eq!(settlement.terminal, Some(Failure::Backend));
            assert!(!settlement.delivered);
            assert!(!stopped.load(Ordering::Relaxed));
        })
        .await
        .expect("ready error must not become ordinary Stop");
    }

    #[test]
    fn binding_preserves_original_operation_configuration_nonce_and_handoff_cursor() {
        let peer = SessionPeerRecord {
            session_id: "original-session".into(),
            account_public_key: "33".repeat(32),
            device_id: "original-device".into(),
            initiated_by_local: true,
        };
        let intent = Intent {
            operation: SessionOperationId {
                namespace: "22".repeat(16),
                sequence: 7,
            },
            request: Request {
                own_account: "aB".repeat(32),
                owner_epoch: 1,
                exit_account: peer.account_public_key.clone(),
                exit_device: peer.device_id.clone(),
                access: ExitDestinationPolicy::InternetOnly,
                system_dns: None,
            },
        };
        let network = ExitNetwork {
            mtu: 1280,
            ipv4: "100.90.0.2".parse().unwrap(),
            ipv6: None,
            dns: vec!["1.1.1.1".parse().unwrap()],
            dns_service: None,
        };
        let codec = Codec::new(network.clone(), intent.request.access).unwrap();
        let mut negotiation = ClientNegotiation::new(peer.clone(), intent.request.access).unwrap();
        assert!(binding(&intent, &peer, &negotiation, 42, &codec).is_err());
        let Control::Hello { nonce, access } = negotiation.hello() else {
            panic!("Hello");
        };
        negotiation
            .accept_configuration(
                &peer,
                Control::Configured {
                    nonce: nonce.clone(),
                    network: network.clone(),
                    access,
                },
            )
            .unwrap();
        negotiation
            .confirm_established(
                &peer,
                &Control::Established {
                    nonce: nonce.clone(),
                },
            )
            .unwrap();
        let actual = binding(&intent, &peer, &negotiation, 42, &codec).unwrap();
        assert_eq!(actual.operation, intent.operation);
        assert_eq!(actual.session_id, peer.session_id);
        assert_eq!(actual.peer_account, peer.account_public_key);
        assert_eq!(actual.peer_device, peer.device_id);
        assert_eq!(
            actual.account_public_key,
            intent.request.own_account.to_ascii_lowercase()
        );
        assert_eq!(actual.network, network);
        assert_eq!(actual.access, access);
        assert_eq!(actual.handshake_nonce, nonce);
        assert_eq!(actual.after_sequence, 42);
        let mut wrong = peer.clone();
        wrong.initiated_by_local = false;
        assert!(matches!(
            binding(&intent, &wrong, &negotiation, 42, &codec),
            Err(Failure::PeerChanged)
        ));
    }
}

#[cfg(windows)]
#[path = "windows_client_packet_handoff.rs"]
pub(super) mod windows;
