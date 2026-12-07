//! Thin host owner of the shared SDK lane. No codec, listener, task or helper ownership.
use centeral_sdk::{
    Client,
    vpn::ExitDestinationPolicy,
    vpn_packet_lane::{
        IncomingVpnPacketAdmission, IncomingVpnPacketApproval, IncomingVpnPacketBinding,
        MAX_PACKETS, MAX_WAIT_MS, VERSION, VpnPacketLane,
    },
};

type Result<T> = std::result::Result<T, String>;

/// A lost registration reply is reconciled by its original tuple, never by a new grant.
pub(crate) async fn register_original(
    client: &Client,
    approval: IncomingVpnPacketApproval,
) -> Result<IncomingVpnPacketAdmission> {
    let received = match client
        .register_incoming_vpn_packet_grant(approval.clone())
        .await
    {
        Ok(admission) => admission,
        Err(original) => match client
            .incoming_vpn_packet_grant(&approval.session_id, &approval.grant.grant_id)
            .await
        {
            Ok(Some(admission)) => admission,
            Ok(None) => {
                return Err(format!(
                    "Incoming packet admission was not observed after original failure: {original}"
                ));
            }
            Err(query) => {
                return Err(format!(
                    "Incoming packet admission remains uncertain: {original}; original tuple query: {query}"
                ));
            }
        },
    };
    if received.approval != approval {
        return Err("Provider returned a different incoming approval".into());
    }
    received.validate().map_err(|e| e.to_string())?;
    Ok(received)
}

pub(crate) struct HostPacketIo {
    lane: Option<VpnPacketLane>,
    closed: Option<Result<()>>,
}
impl HostPacketIo {
    pub(crate) async fn connect(
        client: &Client,
        admission: IncomingVpnPacketAdmission,
        nonce: String,
        access: ExitDestinationPolicy,
        after_sequence: u64,
    ) -> Result<Self> {
        let binding = IncomingVpnPacketBinding {
            version: VERSION,
            admission,
            handshake_nonce: nonce,
            access,
            after_sequence,
        };
        let lane = client
            .connect_incoming_vpn_packet_lane(binding)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Self {
            lane: Some(lane),
            closed: None,
        })
    }
    /// The caller retains this exact future through helper heartbeats and Stop.
    /// Any error is terminal; no partial/uncertain batch is replayed or reconnected.
    pub(crate) async fn exchange(&mut self, packets: Vec<Vec<u8>>) -> Result<Vec<Vec<u8>>> {
        if packets.len() > MAX_PACKETS {
            return Err("Host packet batch exceeds shared lane bound".into());
        }
        exchange_batch(
            self.lane
                .as_mut()
                .ok_or("Host packet lane already closed")?,
            packets,
        )
        .await
    }
    /// ACK plus EOF means only lane-consumer closure. It proves no session, helper,
    /// TUN, DNS, route, grant or child cleanup. Those remain with the existing owner.
    pub(crate) async fn close(&mut self) -> Result<()> {
        if let Some(result) = &self.closed {
            return result.clone();
        }
        let result = match self.lane.as_mut() {
            Some(lane) => lane.close().await.map_err(|e| e.to_string()),
            None => Err("Original host lane close outcome unavailable".into()),
        };
        self.closed = Some(result.clone());
        // Closing the original socket on error is not promoted to an ACK receipt.
        self.lane.take();
        result
    }
}

// The SDK remains the sole binary transport/codec. This small seam also allows
// deterministic testing when a transport has no incoming response available.
trait PacketExchange: Send {
    fn exchange_packets(
        &mut self,
        packets: Vec<Vec<u8>>,
        wait_ms: u16,
    ) -> impl std::future::Future<Output = Result<Vec<Vec<u8>>>> + Send;
}
impl PacketExchange for VpnPacketLane {
    async fn exchange_packets(
        &mut self,
        packets: Vec<Vec<u8>>,
        wait_ms: u16,
    ) -> Result<Vec<Vec<u8>>> {
        self.exchange(packets, wait_ms)
            .await
            .map_err(|error| error.to_string())
    }
}
async fn exchange_batch(
    lane: &mut impl PacketExchange,
    packets: Vec<Vec<u8>>,
) -> Result<Vec<Vec<u8>>> {
    // Sending a full batch must not wait for unrelated return traffic before the
    // next outgoing batch can run. Empty polls retain the existing idle bound.
    let wait_ms = if packets.is_empty() { MAX_WAIT_MS } else { 0 };
    lane.exchange_packets(packets, wait_ms).await
}

#[cfg(test)]
mod pacing_tests {
    use super::*;
    use std::{future::Future, pin::Pin, task::Poll};
    use tokio::sync::oneshot;

    struct NoIncomingTransport {
        delivered: Vec<Vec<u8>>,
        idle_release: oneshot::Receiver<()>,
        waits: Vec<u16>,
    }
    impl PacketExchange for NoIncomingTransport {
        async fn exchange_packets(
            &mut self,
            packets: Vec<Vec<u8>>,
            wait_ms: u16,
        ) -> Result<Vec<Vec<u8>>> {
            self.delivered.extend(packets);
            self.waits.push(wait_ms);
            if wait_ms != 0 {
                // Model the owned transport's absent-response wait. The test
                // deliberately never releases this gate during active sends.
                let _ = (&mut self.idle_release).await;
            }
            Ok(Vec::new())
        }
    }
    async fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
        let mut future = future;
        std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
    }

    #[tokio::test]
    async fn active_batches_progress_without_incoming_response_or_idle_release() {
        let (_release, idle_release) = oneshot::channel();
        let mut transport = NoIncomingTransport {
            delivered: Vec::new(),
            idle_release,
            waits: Vec::new(),
        };
        {
            let sends = async {
                exchange_batch(&mut transport, vec![vec![1], vec![2]]).await?;
                exchange_batch(&mut transport, vec![vec![3]]).await
            };
            tokio::pin!(sends);
            assert!(
                matches!(poll_once(sends.as_mut()).await, Poll::Ready(Ok(packets)) if packets.is_empty()),
                "outgoing batches must complete even while the no-response idle gate stays closed"
            );
        }
        assert_eq!(transport.delivered, vec![vec![1], vec![2], vec![3]]);
        assert_eq!(transport.waits, vec![0, 0]);
    }

    #[tokio::test]
    async fn empty_poll_waits_for_its_owned_transport_then_finishes() {
        let (release, idle_release) = oneshot::channel();
        let mut transport = NoIncomingTransport {
            delivered: Vec::new(),
            idle_release,
            waits: Vec::new(),
        };
        {
            let poll = exchange_batch(&mut transport, Vec::new());
            tokio::pin!(poll);
            assert!(poll_once(poll.as_mut()).await.is_pending());
            release.send(()).unwrap();
            assert!(
                tokio::time::timeout(std::time::Duration::from_secs(1), poll)
                    .await
                    .unwrap()
                    .unwrap()
                    .is_empty()
            );
        }
        assert!(transport.delivered.is_empty());
        assert_eq!(transport.waits, vec![MAX_WAIT_MS]);
    }
}
