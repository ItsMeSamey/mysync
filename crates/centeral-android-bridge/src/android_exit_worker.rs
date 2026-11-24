//! Drives the one original Provider-issued lane from an owned Kotlin executor.
use super::{
    android_exit_flows::{AndroidExitFlows, OriginalNetwork},
    android_exit_system_dns::{PlatformDns, SystemDns},
    vpn_host,
};
use centeral_sdk::vpn_packet_lane::MAX_PACKETS;
use std::{
    collections::BTreeSet,
    io,
    net::Ipv4Addr,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

pub(super) trait ExitOwner: OriginalNetwork + PlatformDns {
    /// Verify the egress object holds exactly the DNS settings discussed during review.
    fn matches_dns(&self, dns: &[std::net::IpAddr]) -> io::Result<()>;
    fn bind_protected_ipv4(&self, protected: &BTreeSet<Ipv4Addr>) -> io::Result<()>;
    /// Fence, cancel and join every original socket and the original Network observer.
    fn shutdown_original(&self) -> io::Result<()>;
}

/// Retained by the JNI operation owner after an unresolved shutdown. Only the original
/// cleanup capability can retry join and publish the worker finish receipt.
pub(super) struct ExitWorker<N: ExitOwner> {
    platform: N,
    lane: Option<vpn_host::OriginalExitLane>,
    attempted: bool,
}

impl<N: ExitOwner> ExitWorker<N> {
    pub(super) fn new(platform: N) -> Self {
        Self {
            platform,
            lane: None,
            attempted: false,
        }
    }

    pub(super) fn run(&mut self, owner: &str) -> Result<(), String> {
        if self.attempted {
            return Err("Original exit worker already attempted".into());
        }
        self.attempted = true;
        self.lane = Some(vpn_host::claim_lane(owner)?);
        let lane = self
            .lane
            .as_mut()
            .ok_or("Original exit worker lost its lane")?;
        let result = drive(lane, self.platform.clone());
        lane.request_stop();
        result
    }

    /// Keep this worker if either original join or native finish fails.
    pub(super) fn finish(&mut self) -> Result<(), String> {
        self.platform
            .shutdown_original()
            .map_err(|error| error.to_string())?;
        if let Some(lane) = self.lane.as_mut() {
            lane.finish()?;
        }
        self.lane = None;
        Ok(())
    }
}

fn drive(lane: &mut vpn_host::OriginalExitLane, platform: impl ExitOwner) -> Result<(), String> {
    let protected = lane.protected_ipv4()?;
    platform
        .bind_protected_ipv4(&protected)
        .map_err(|error| error.to_string())?;
    let binding = lane.binding();
    platform
        .matches_dns(&binding.admission.approval.network.dns)
        .map_err(|error| error.to_string())?;
    let mut flows = AndroidExitFlows::new(platform.clone(), binding, protected.clone())
        .map_err(|_| "Invalid original exit packet scope")?;
    let mut system_dns = flows
        .policy()
        .system_dns_endpoint()
        .map(|endpoint| {
            SystemDns::new(
                platform.clone(),
                binding.admission.approval.network.ipv4,
                endpoint,
                &protected.iter().copied().collect::<Vec<_>>(),
                binding.admission.approval.network.mtu,
                rand::random(),
            )
        })
        .transpose()
        .map_err(|error| error.to_string())?;
    let start = Instant::now();
    let time = || -> Result<(u64, u64), String> {
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "Invalid wall clock")?;
        let tick = u64::try_from(start.elapsed().as_millis())
            .map_err(|_| "Exit monotonic clock exhausted")?;
        Ok((wall.as_secs(), tick))
    };
    loop {
        if lane.protected_ipv4()? != protected {
            return Err("Original protected transport destinations changed".into());
        }
        let (unix, tick) = time()?;
        let mut outgoing = Vec::new();
        let mut publish = |packet: &[u8]| {
            let length = u16::try_from(packet.len())
                .map_err(|_| io::Error::other("Exit datagram exceeds negotiated framing"))?;
            let mut frame = Vec::with_capacity(8 + packet.len());
            frame.extend_from_slice(b"CVPN\x01\x00");
            frame.extend_from_slice(&length.to_be_bytes());
            frame.extend_from_slice(packet);
            outgoing.push(frame);
            Ok(())
        };
        if let Some(dns) = system_dns.as_mut() {
            let dns_budget = MAX_PACKETS / 2;
            dns.step(flows.policy(), unix, tick, dns_budget, &mut publish)
                .map_err(|error| error.to_string())?;
            flows
                .step_budget(unix, tick, MAX_PACKETS - dns_budget, &mut publish)
                .map_err(|error| error.to_string())?;
        } else {
            flows
                .step(unix, tick, &mut publish)
                .map_err(|error| error.to_string())?;
        }
        platform
            .current(|| Ok(()))
            .map_err(|error| error.to_string())?;
        let received = lane.exchange(outgoing)?;
        if lane.protected_ipv4()? != protected {
            return Err("Original protected transport destinations changed".into());
        }
        let (unix, tick) = time()?;
        for frame in received {
            // The SDK's Incoming lane validated framing and binding before returning each frame.
            let packet = frame.get(8..).ok_or("Invalid exit lane datagram")?;
            if let Some(dns) = system_dns.as_mut()
                && flows.policy().system_dns_ingress(packet, unix)
            {
                dns.ingest(packet, tick)
                    .map_err(|error| error.to_string())?;
            } else {
                flows
                    .receive(packet, unix, tick, rand::random())
                    .map_err(|error| error.to_string())?;
            }
        }
    }
}
