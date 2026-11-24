//! Bounded original SDK exchange, retaining entered work across Stop.
use crate::service::windows_adapter_first_write::FirstCommandWriter;
use centeral_sdk::{
    vpn::PacketDirection,
    vpn_packet_lane::{MAX_WAIT_MS, VpnPacketBinding, VpnPacketLane},
};
use centeral_vpn::windows_adapter_protocol::windows_forward_wire::{
    Batch, IO_WAIT, read_batch, write_batch,
};
use std::{future::Future, io};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::timeout,
};

pub(super) trait Lane {
    fn exchange(
        &mut self,
        packets: Vec<Vec<u8>>,
        wait_ms: u16,
    ) -> impl Future<Output = io::Result<Vec<Vec<u8>>>> + Send;
}
impl Lane for VpnPacketLane {
    async fn exchange(&mut self, packets: Vec<Vec<u8>>, wait_ms: u16) -> io::Result<Vec<Vec<u8>>> {
        VpnPacketLane::exchange(self, packets, wait_ms)
            .await
            .map_err(|_| bad())
    }
}

pub(super) async fn forward_batches(
    read: &mut (impl AsyncRead + Unpin),
    write: &mut (impl AsyncWrite + Unpin),
    lane: &mut impl Lane,
    binding: &VpnPacketBinding,
    drops: &mut u64,
    helper_stopped: &mut bool,
    active: impl Fn() -> bool + Sync,
    signal: tokio::sync::watch::Receiver<bool>,
    expires: tokio::time::Instant,
) -> io::Result<()> {
    let mut incoming: Vec<Vec<u8>> = Vec::new();
    let mut ticket = 1u64;
    loop {
        if !active() {
            *drops += incoming.len() as u64;
            stop_packets(read, write, ticket).await?;
            *helper_stopped = true;
            return Ok(());
        }
        for packet in &incoming {
            binding
                .validate_datagram(packet, PacketDirection::ToClient)
                .map_err(|_| bad())?;
        }
        let outgoing = Batch::Deliver {
            ticket,
            packets: std::mem::take(&mut incoming),
        };
        let deadline = expires.min(tokio::time::Instant::now() + IO_WAIT);
        let before = || {
            if active() {
                Ok(())
            } else {
                Err(io::ErrorKind::Interrupted.into())
            }
        };
        let mut guarded = FirstCommandWriter {
            stream: write,
            stop: signal.clone(),
            deadline,
            attempted: false,
            before_poll: &before,
            on_submit: &|| {},
        };
        let sent = tokio::time::timeout_at(deadline, write_batch(&mut guarded, &outgoing))
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))
            .and_then(|result| result);
        let attempted = guarded.attempted;
        drop(guarded);
        if let Err(error) = sent {
            if attempted || active() {
                return Err(error);
            }
            if let Batch::Deliver { packets, .. } = outgoing {
                incoming = packets;
            }
            continue;
        }
        let response = timeout(IO_WAIT, read_batch(read))
            .await
            .map_err(|_| io::ErrorKind::TimedOut)??;
        let Batch::Collect {
            ticket: echo,
            packets,
            dropped,
        } = response
        else {
            return Err(bad());
        };
        if echo != ticket {
            return Err(bad());
        }
        *drops += u64::from(dropped);
        ticket = ticket.checked_add(1).ok_or_else(bad)?;
        for packet in &packets {
            binding
                .validate_datagram(packet, PacketDirection::FromClient)
                .map_err(|_| bad())?;
        }
        if active() {
            let wait = if packets.is_empty() { MAX_WAIT_MS } else { 0 };
            // The original binary exchange is bounded by the SDK. Stop never
            // abandons, reconnects or retries a batch that might have entered.
            match lane.exchange(packets, wait).await {
                Ok(packets) => incoming = packets,
                Err(error) => {
                    // The separate helper pipe is still aligned. Seal its
                    // original packet session before reporting lane failure.
                    stop_packets(read, write, ticket).await?;
                    *helper_stopped = true;
                    return Err(error);
                }
            }
        } else {
            *drops += packets.len() as u64;
        }
    }
}

async fn stop_packets(
    read: &mut (impl AsyncRead + Unpin),
    write: &mut (impl AsyncWrite + Unpin),
    ticket: u64,
) -> io::Result<()> {
    timeout(IO_WAIT, write_batch(write, &Batch::Stop { ticket }))
        .await
        .map_err(|_| io::ErrorKind::TimedOut)??;
    let response = timeout(IO_WAIT, read_batch(read))
        .await
        .map_err(|_| io::ErrorKind::TimedOut)??;
    if response != (Batch::Stopped { ticket }) {
        return Err(bad());
    }
    Ok(())
}

fn bad() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "original Windows packet forwarding unavailable",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::{
        protocol::SessionOperationId,
        vpn::{ExitDestinationPolicy, ExitNetwork},
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::{
        io::duplex,
        sync::oneshot,
        time::{Instant, timeout},
    };

    struct HeldLane {
        entered: Option<oneshot::Sender<()>>,
        release: Option<oneshot::Receiver<()>>,
        calls: AtomicUsize,
    }
    impl Lane for HeldLane {
        async fn exchange(
            &mut self,
            packets: Vec<Vec<u8>>,
            _wait: u16,
        ) -> io::Result<Vec<Vec<u8>>> {
            assert!(packets.is_empty());
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.take().unwrap().send(()).unwrap();
            self.release.take().unwrap().await.unwrap();
            Ok(vec![])
        }
    }
    fn binding() -> VpnPacketBinding {
        VpnPacketBinding {
            version: 1,
            account_public_key: "11".repeat(32),
            operation: SessionOperationId {
                namespace: "22".repeat(16),
                sequence: 6,
            },
            session_id: "original".into(),
            peer_account: "33".repeat(32),
            peer_device: "original-peer".into(),
            network: ExitNetwork {
                mtu: 1280,
                ipv4: "10.44.0.2".parse().unwrap(),
                ipv6: None,
                dns: vec!["1.1.1.1".parse().unwrap()],
                dns_service: None,
            },
            access: ExitDestinationPolicy::InternetOnly,
            handshake_nonce: "44".repeat(16),
            after_sequence: 9,
        }
    }
    #[tokio::test]
    async fn entered_sdk_exchange_settles_before_stop_and_exact_helper_ack() {
        let (provider, mut helper) = duplex(29);
        let (mut rx, mut tx) = tokio::io::split(provider);
        let (entered, seen) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let mut lane = HeldLane {
            entered: Some(entered),
            release: Some(released),
            calls: AtomicUsize::new(0),
        };
        let active = AtomicBool::new(true);
        let (_owner, stop) = tokio::sync::watch::channel(false);
        let mut drops = 0;
        let mut joined = false;
        let binding = binding();
        let worker = forward_batches(
            &mut rx,
            &mut tx,
            &mut lane,
            &binding,
            &mut drops,
            &mut joined,
            || active.load(Ordering::SeqCst),
            stop,
            Instant::now() + IO_WAIT * 2,
        );
        let native = async {
            assert_eq!(
                read_batch(&mut helper).await.unwrap(),
                Batch::Deliver {
                    ticket: 1,
                    packets: vec![]
                }
            );
            write_batch(
                &mut helper,
                &Batch::Collect {
                    ticket: 1,
                    packets: vec![],
                    dropped: 0,
                },
            )
            .await
            .unwrap();
            seen.await.unwrap();
            active.store(false, Ordering::SeqCst);
            assert!(
                timeout(
                    std::time::Duration::from_millis(20),
                    read_batch(&mut helper)
                )
                .await
                .is_err()
            );
            release.send(()).unwrap();
            assert_eq!(
                read_batch(&mut helper).await.unwrap(),
                Batch::Stop { ticket: 2 }
            );
            write_batch(&mut helper, &Batch::Stopped { ticket: 2 })
                .await
                .unwrap();
        };
        let (result, ()) = tokio::join!(worker, native);
        result.unwrap();
        assert!(joined);
        assert_eq!(lane.calls.load(Ordering::SeqCst), 1);
        assert_eq!(drops, 0);
    }
    #[tokio::test]
    async fn mismatched_ticket_poison_prevents_second_write_or_sdk_exchange() {
        let (provider, mut helper) = duplex(99);
        let (mut rx, mut tx) = tokio::io::split(provider);
        let mut lane = HeldLane {
            entered: None,
            release: None,
            calls: AtomicUsize::new(0),
        };
        let (_owner, stop) = tokio::sync::watch::channel(false);
        let mut drops = 0;
        let mut joined = false;
        let binding = binding();
        let worker = async {
            let result = forward_batches(
                &mut rx,
                &mut tx,
                &mut lane,
                &binding,
                &mut drops,
                &mut joined,
                || true,
                stop,
                Instant::now() + IO_WAIT * 2,
            )
            .await;
            drop(rx);
            drop(tx);
            result
        };
        let peer = async {
            assert_eq!(
                read_batch(&mut helper).await.unwrap(),
                Batch::Deliver {
                    ticket: 1,
                    packets: vec![]
                }
            );
            write_batch(
                &mut helper,
                &Batch::Collect {
                    ticket: 2,
                    packets: vec![],
                    dropped: 0,
                },
            )
            .await
            .unwrap();
            assert_eq!(
                read_batch(&mut helper).await.unwrap_err().kind(),
                io::ErrorKind::UnexpectedEof
            );
        };
        let (result, ()) = tokio::join!(worker, peer);
        assert!(result.is_err());
        assert!(!joined);
        assert_eq!(lane.calls.load(Ordering::SeqCst), 0);
    }
}
