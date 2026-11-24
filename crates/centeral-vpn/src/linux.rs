//! Linux exit-node backend using an ordinary, nonpersistent TUN and owned nftables table.
//!
//! Requires existing IPv4 forwarding and CAP_NET_ADMIN through the application's
//! normal installation/authorization. It never invokes sudo, changes sysctls,
//! replaces a default route, or flushes another application's firewall rules.
//! IPv6 exit hosting is deliberately rejected until its forwarding backend exists.

use crate::host_packet_io::{HostPacketIo, register_original};
use crate::negotiation::{Control, HostNegotiation};
use crate::{Error, Result};
use centeral_sdk::Client;
use centeral_sdk::protocol::{Event, SessionStatus};
use centeral_sdk::vpn::{AdmittedVpnSession, ExitNetwork, PacketDirection};
use centeral_sdk::vpn_packet_lane::{IncomingVpnPacketApproval, MAX_PACKETS};
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::watch;
use tun_rs::{AsyncDevice, DeviceBuilder};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug)]
pub struct LinuxExitConfig {
    /// The host address in a /30 dedicated to this one client lease.
    pub host_address: Ipv4Addr,
    pub network: ExitNetwork,
    /// New file in the application's owned state directory. Recovery only acts
    /// on the unique table identity recorded here; it never removes by prefix.
    pub journal_path: PathBuf,
    /// Absolute installed tool paths, selected by trusted application setup.
    pub ip_program: PathBuf,
    pub nft_program: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExitCleanupJournal {
    pub version: u8,
    pub generation: String,
    pub interface: String,
    pub interface_index: Option<u32>,
    pub table: String,
    pub phase: String,
    pub session_id: String,
    pub owner_pid: u32,
    pub owner_start_ticks: u64,
    pub owner_boot_id: String,
    pub host_dns_changed: bool,
    pub global_forwarding_changed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExitRunOutcome {
    pub terminal_error: Option<String>,
    pub session_close_error: Option<String>,
    pub cleanup_error: Option<String>,
    pub packet_workers_joined: bool,
    pub tun_closed: bool,
    pub firewall_removed: bool,
    pub denied_packets: u64,
    pub host_dns_changed: bool,
    pub global_forwarding_changed: bool,
}

/// Must be shut down explicitly. Dropping it still closes the nonpersistent TUN,
/// removing its connected route, but retains the journal for firewall recovery.
#[must_use = "call run or shutdown to remove the owned firewall table"]
pub struct LinuxExitNode {
    device: Option<AsyncDevice>,
    config: LinuxExitConfig,
    journal: ExitCleanupJournal,
    admission: Option<AdmittedVpnSession>,
    firewall_removed: bool,
}

impl LinuxExitConfig {
    pub fn validate(&self) -> Result<()> {
        self.network.validate()?;
        if self.network.ipv6.is_some() {
            return Err(Error::Prerequisite(
                "Linux IPv6 exit forwarding is not implemented",
            ));
        }
        if self.network.dns.contains(&self.host_address.into()) {
            return Err(Error::Configuration(
                "the exit host does not provide a DNS resolver",
            ));
        }
        if !self.ip_program.is_absolute() || !self.nft_program.is_absolute() {
            return Err(Error::Configuration("network tool paths must be absolute"));
        }
        let host = u32::from(self.host_address);
        let client = u32::from(self.network.ipv4);
        if host & !3 != client & !3
            || host == client
            || !matches!(host & 3, 1 | 2)
            || !matches!(client & 3, 1 | 2)
        {
            return Err(Error::Configuration(
                "host and client must be distinct hosts in one dedicated /30",
            ));
        }
        if !self.host_address.is_private()
            && !(self.host_address.octets()[0] == 100
                && (64..=127).contains(&self.host_address.octets()[1]))
        {
            return Err(Error::Configuration(
                "the VPN client pool must use private or shared address space",
            ));
        }
        Ok(())
    }
}

impl LinuxExitNode {
    /// Create only after the user approved exit-node hosting and the exact peer
    /// grant was admitted. No address/table is reused or adopted from another owner.
    pub async fn prepare(config: LinuxExitConfig, admission: AdmittedVpnSession) -> Result<Self> {
        config.validate()?;
        admission.check_active(now())?;
        if admission.network() != &config.network {
            return Err(Error::Configuration(
                "network differs from the admitted lease",
            ));
        }
        if std::fs::read_to_string("/proc/sys/net/ipv4/ip_forward")?.trim() != "1" {
            return Err(Error::Prerequisite(
                "IPv4 forwarding must be enabled by ordinary system administration",
            ));
        }
        use std::os::unix::fs::FileTypeExt;
        if !std::fs::metadata("/dev/net/tun")?
            .file_type()
            .is_char_device()
        {
            return Err(Error::Prerequisite(
                "an existing system TUN character device is required",
            ));
        }
        let routes = command(
            &config.ip_program,
            &["-j", "-4", "route", "show", "table", "all"],
            None,
            "inspect routes",
        )
        .await?;
        ensure_pool_unoccupied(&routes, config.host_address)?;
        let mut random = [0u8; 16];
        getrandom::fill(&mut random)
            .map_err(|_| Error::Prerequisite("operating-system random source"))?;
        let generation: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let table = format!("centeral_vpn_{generation}");
        let journal = ExitCleanupJournal {
            version: 1,
            generation,
            interface: String::new(),
            interface_index: None,
            table,
            phase: "preparing".into(),
            session_id: admission.session_id().into(),
            owner_pid: std::process::id(),
            owner_start_ticks: process_start(std::process::id())?
                .ok_or(Error::Prerequisite("own process identity"))?,
            owner_boot_id: std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?
                .trim()
                .into(),
            host_dns_changed: false,
            global_forwarding_changed: false,
        };
        admission.check_active(now())?;
        create_journal(&config.journal_path, &journal)?;
        // An unnamed allocation asks the kernel for a new interface instead of
        // attaching to a caller-supplied existing name. The system TUN node was
        // checked above; the backend never asks the library to create that node.
        let device = match DeviceBuilder::new()
            .mtu(config.network.mtu)
            .ipv4(config.host_address, 30, None)
            .packet_information(false)
            .enable(false)
            .build_async()
        {
            Ok(device) => device,
            Err(error) => {
                let mut closed = journal;
                closed.phase = "tun-creation-failed".into();
                replace_journal(&config.journal_path, &closed)?;
                return Err(Error::Io(error));
            }
        };
        let mut owner = Self {
            device: Some(device),
            config,
            journal,
            admission: Some(admission),
            firewall_removed: false,
        };
        owner.journal.interface = owner.device.as_ref().expect("owned device").name()?;
        owner.journal.interface_index =
            Some(owner.device.as_ref().expect("owned device").if_index()?);
        if !valid_interface_name(&owner.journal.interface) {
            return Err(Error::Configuration(
                "kernel returned an unsupported interface name",
            ));
        }
        replace_journal(&owner.config.journal_path, &owner.journal)?;
        let rules = firewall_rules(&owner.journal, owner.config.network.ipv4);
        let setup: Result<()> = async {
            command(
                &owner.config.nft_program,
                &["-f", "-"],
                Some(rules.as_bytes()),
                "create exit firewall",
            )
            .await?;
            owner.journal.phase = "firewall-created".into();
            replace_journal(&owner.config.journal_path, &owner.journal)?;
            owner
                .admission
                .as_ref()
                .expect("owned admission")
                .check_active(now())?;
            owner.device.as_ref().expect("owned device").enabled(true)?;
            owner.journal.phase = "ready".into();
            replace_journal(&owner.config.journal_path, &owner.journal)?;
            Ok(())
        }
        .await;
        if let Err(error) = setup {
            owner.device.take();
            // A timeout can have applied nft. Reconcile the exact generation
            // before removal; preserve the journal if cleanup cannot complete.
            let _ = owner.remove_firewall().await;
            return Err(error);
        }
        Ok(owner)
    }

    /// Pump this exact admitted incoming session through the shared SDK binary lane.
    /// The owner must retain this whole future through cleanup; request Stop instead
    /// of aborting it. No packet task is detached and no JSON packet fallback exists.
    pub async fn run(
        mut self,
        client: &Client,
        expected_account: &str,
        after_sequence: u64,
        mut stop: watch::Receiver<bool>,
    ) -> ExitRunOutcome {
        let mut admission = self.admission.take().expect("owned admission");
        let denied_packets = AtomicU64::new(0);
        let mut packet_admission = None;
        let mut lane_close_error = None;
        let pinned = match client.pin_provider_generation().await {
            Ok(pinned) if client.shares_pinned_provider_generation(&pinned) => Ok(pinned),
            Ok(_) => Err(Error::Prerequisite(
                "pin the Provider before admitting the VPN session",
            )),
            Err(error) => Err(Error::Provider(error)),
        };
        let terminal = if let Some(device) = self.device.as_ref() {
            match &pinned {
                Ok(client) => async {
                    check_owner(client, expected_account, &admission).await?;
                    if stop_requested(&stop) { return Ok(()); }
                    let peer = client.session_peer(admission.session_id()).await?;
                    let approval = original_packet_approval(expected_account, &admission, peer)?;
                    // Retain this exact registration through completion, including
                    // reconciliation of an uncertain reply by its original tuple.
                    let registered = register_original(client, approval).await
                        .map_err(|_| Error::Prerequisite("Original incoming packet registration was not confirmed"))?;
                    packet_admission = Some(registered.clone());
                    if stop_requested(&stop) { return Ok(()); }
                    let negotiated = tokio::select! {
                        result = negotiate_exit(client, &admission, after_sequence) => result.map(Some),
                        result = monitor_owner(client, expected_account, &admission) => result.map(|()| None),
                        _ = wait_stop(&mut stop) => Ok(None),
                    }?;
                    let Some((sequence, negotiation)) = negotiated else { return Ok(()); };
                    admission.restrict_to(negotiation.selected_access()?)?;
                    check_owner(client, expected_account, &admission).await?;
                    if stop_requested(&stop) { return Ok(()); }
                    // Established has been sent. Hand off the exact consumed Ready
                    // cursor, leaving later events to the one binary lane reader.
                    let mut lane = HostPacketIo::connect(client, registered,
                        negotiation.established_nonce()?.to_owned(),
                        negotiation.selected_access()?, sequence).await
                        .map_err(|_| Error::Prerequisite("Original incoming binary packet lane was not admitted"))?;
                    let authority = OriginalAuthority { client, account: expected_account, lease: &admission };
                    let (result, close_error) = forward_and_close(device, &mut lane, &admission,
                        &authority, &mut stop, &denied_packets).await;
                    lane_close_error = close_error;
                    result
                }.await,
                Err(_) => Err(Error::Prerequisite("the original Provider cannot be pinned")),
            }
        } else {
            Err(Error::Configuration("exit node is already closed"))
        };
        admission.revoke();
        // The lane's entered exchange and close are settled before the scoped
        // packet owner ends and the exact nonpersistent TUN is dropped.
        self.device.take();
        let mut packet_grant_error = None;
        if let (Ok(original), Some(registered)) = (&pinned, packet_admission.as_ref()) {
            packet_grant_error = original
                .revoke_incoming_vpn_packet_grant(registered)
                .await
                .err()
                .map(|error| {
                    format!("Incoming packet grant revocation was not confirmed: {error}")
                });
        }
        // Even unknown registration is reconciled by closing this same session;
        // no new Provider or grant is discovered to manufacture a cleanup result.
        let session_close_error = match pinned {
            Ok(pinned) => pinned
                .close_session(admission.session_id())
                .await
                .err()
                .map(|_| "Session close was not confirmed".into()),
            Err(_) => Some("Original Provider was unavailable for session cleanup".into()),
        };
        let cleanup = self.shutdown().await;
        let cleanup_errors: Vec<_> = [
            lane_close_error,
            packet_grant_error,
            cleanup.as_ref().err().map(ToString::to_string),
        ]
        .into_iter()
        .flatten()
        .collect();
        ExitRunOutcome {
            terminal_error: terminal.err().map(|error| error.to_string()),
            session_close_error,
            cleanup_error: (!cleanup_errors.is_empty()).then(|| cleanup_errors.join("; ")),
            packet_workers_joined: true,
            tun_closed: self.device.is_none(),
            firewall_removed: self.firewall_removed,
            denied_packets: denied_packets.load(Ordering::Relaxed),
            host_dns_changed: false,
            global_forwarding_changed: false,
        }
    }

    pub async fn shutdown(&mut self) -> Result<()> {
        if let Some(admission) = self.admission.as_mut() {
            admission.revoke();
        }
        // Stop packet delivery first. This also removes the connected route.
        self.device.take();
        self.journal.phase = "tun-closed-firewall-cleanup-pending".into();
        let pending_write = replace_journal(&self.config.journal_path, &self.journal);
        // Persistence failure must not keep a live firewall table behind. The
        // in-memory exact generation is sufficient to attempt owned cleanup.
        let cleanup = self.remove_firewall().await;
        cleanup?;
        pending_write
    }

    async fn remove_firewall(&mut self) -> Result<()> {
        remove_owned_firewall(&self.config.nft_program, &self.journal).await?;
        self.firewall_removed = true;
        self.journal.phase = "closed".into();
        replace_journal(&self.config.journal_path, &self.journal)?;
        Ok(())
    }
}

/// Reconcile an earlier process's exact firewall journal after it has exited.
/// No live owner's table or interface can be adopted or removed by this call.
pub async fn recover_cleanup(
    journal_path: &Path,
    nft_program: &Path,
) -> Result<ExitCleanupJournal> {
    if !nft_program.is_absolute() {
        return Err(Error::Configuration("network tool path must be absolute"));
    }
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(journal_path)?
        .take(8193)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 8192 {
        return Err(Error::Configuration("exit journal is oversized"));
    }
    let mut journal: ExitCleanupJournal = serde_json::from_slice(&bytes)
        .map_err(|_| Error::Configuration("exit cleanup journal is invalid"))?;
    if journal.version != 1
        || journal.generation.len() != 32
        || !journal
            .generation
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
        || journal.table != format!("centeral_vpn_{}", journal.generation)
        || (!journal.interface.is_empty() && !valid_interface_name(&journal.interface))
        || journal.interface_index == Some(0)
        || journal.host_dns_changed
        || journal.global_forwarding_changed
    {
        return Err(Error::Configuration(
            "exit cleanup journal ownership is invalid",
        ));
    }
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    if boot.trim() == journal.owner_boot_id
        && process_start(journal.owner_pid)? == Some(journal.owner_start_ticks)
    {
        return Err(Error::Prerequisite(
            "the original exit-node process is still alive",
        ));
    }
    remove_owned_firewall(nft_program, &journal).await?;
    journal.phase = "closed".into();
    replace_journal(journal_path, &journal)?;
    Ok(journal)
}

async fn remove_owned_firewall(nft_program: &Path, journal: &ExitCleanupJournal) -> Result<()> {
    let listing = command(
        nft_program,
        &["-j", "list", "tables"],
        None,
        "inspect firewall ownership",
    )
    .await?;
    let values: serde_json::Value = serde_json::from_slice(&listing)
        .map_err(|_| Error::Configuration("nftables returned invalid JSON"))?;
    let tables = values
        .get("nftables")
        .and_then(|value| value.as_array())
        .ok_or(Error::Configuration("nftables returned no table list"))?;
    let found = tables
        .iter()
        .filter_map(|row| row.get("table"))
        .find(|table| {
            table.get("family").and_then(|value| value.as_str()) == Some("inet")
                && table.get("name").and_then(|value| value.as_str())
                    == Some(journal.table.as_str())
        });
    if let Some(table) = found {
        let _ = table;
        let detail = command(
            nft_program,
            &["-j", "list", "table", "inet", &journal.table],
            None,
            "inspect exact exit firewall",
        )
        .await?;
        let detail: serde_json::Value = serde_json::from_slice(&detail)
            .map_err(|_| Error::Configuration("nftables returned invalid table JSON"))?;
        let table = detail
            .get("nftables")
            .and_then(|value| value.as_array())
            .and_then(|rows| {
                rows.iter()
                    .filter_map(|row| row.get("table"))
                    .find(|table| {
                        table.get("family").and_then(|value| value.as_str()) == Some("inet")
                            && table.get("name").and_then(|value| value.as_str())
                                == Some(journal.table.as_str())
                    })
            })
            .ok_or(Error::Configuration(
                "exact firewall table was not identified",
            ))?;
        let expected = format!("centeral:{}", journal.generation);
        if table.get("comment").and_then(|value| value.as_str()) != Some(expected.as_str()) {
            return Err(Error::Configuration(
                "firewall table ownership changed; no cleanup attempted",
            ));
        }
        command(
            nft_program,
            &["delete", "table", "inet", &journal.table],
            None,
            "remove owned exit firewall",
        )
        .await?;
    }
    Ok(())
}

fn process_start(pid: u32) -> Result<Option<u64>> {
    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::Io(error)),
    };
    let value = stat
        .rsplit_once(')')
        .and_then(|(_, fields)| fields.split_whitespace().nth(19))
        .ok_or(Error::Configuration("process identity is invalid"))?;
    Ok(Some(value.parse().map_err(|_| {
        Error::Configuration("process birth is invalid")
    })?))
}

async fn wait_stop(stop: &mut watch::Receiver<bool>) {
    loop {
        if *stop.borrow() || stop.changed().await.is_err() {
            return;
        }
    }
}

// Keep this metric saturating without relying on AtomicU64::try_update, which is
// newer than the workspace MSRV. It never authorizes a packet or changes ordering.
fn record_denied_packet(counter: &AtomicU64) {
    let mut current = counter.load(Ordering::Relaxed);
    while current != u64::MAX {
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return,
            Err(observed) => current = observed,
        }
    }
}

// The production implementation uses the existing TUN and SDK lane; these narrow
// seams let lifecycle regressions run without a TUN, routes, sockets or helpers.
trait PacketDevice: Sync {
    fn poll_packet(
        &self,
        cx: &mut std::task::Context<'_>,
        buffer: &mut [u8],
    ) -> std::task::Poll<std::io::Result<usize>>;
    fn poll_send_packet(
        &self,
        cx: &mut std::task::Context<'_>,
        packet: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>>;
}
impl PacketDevice for AsyncDevice {
    fn poll_packet(
        &self,
        cx: &mut std::task::Context<'_>,
        buffer: &mut [u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.poll_recv(cx, buffer)
    }
    fn poll_send_packet(
        &self,
        cx: &mut std::task::Context<'_>,
        packet: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.poll_send(cx, packet)
    }
}
trait PacketLane: Send {
    fn exchange(
        &mut self,
        packets: Vec<Vec<u8>>,
    ) -> impl std::future::Future<Output = std::result::Result<Vec<Vec<u8>>, String>> + Send;
    fn close(
        &mut self,
    ) -> impl std::future::Future<Output = std::result::Result<(), String>> + Send;
}
impl PacketLane for HostPacketIo {
    async fn exchange(
        &mut self,
        packets: Vec<Vec<u8>>,
    ) -> std::result::Result<Vec<Vec<u8>>, String> {
        HostPacketIo::exchange(self, packets).await
    }
    async fn close(&mut self) -> std::result::Result<(), String> {
        HostPacketIo::close(self).await
    }
}
trait PacketAuthority: Sync {
    fn check(&self) -> impl std::future::Future<Output = Result<()>> + Send;
}
struct OriginalAuthority<'a> {
    client: &'a Client,
    account: &'a str,
    lease: &'a AdmittedVpnSession,
}
impl PacketAuthority for OriginalAuthority<'_> {
    async fn check(&self) -> Result<()> {
        check_owner(self.client, self.account, self.lease).await
    }
}
fn stop_requested(stop: &watch::Receiver<bool>) -> bool {
    *stop.borrow() || stop.has_changed().is_err()
}

fn original_packet_approval(
    account: &str,
    lease: &AdmittedVpnSession,
    peer: centeral_sdk::protocol::SessionPeerRecord,
) -> Result<IncomingVpnPacketApproval> {
    if peer.initiated_by_local || !lease.matches_peer(&peer) {
        return Err(Error::Prerequisite("VPN incoming peer route changed"));
    }
    let approval = IncomingVpnPacketApproval {
        account_public_key: account.to_owned(),
        session_id: lease.session_id().to_owned(),
        peer,
        grant: lease.grant().clone(),
        network: lease.network().clone(),
    };
    approval.validate()?;
    Ok(approval)
}

// tun-rs 2.8.18 poll_send performs the synchronous packet send inside try_io.
// Pending means no write was accepted. Poll it before Stop so a ready error,
// short write, or complete packet is never hidden by concurrent cancellation.
async fn settle_tun_write(
    device: &impl PacketDevice,
    packet: &[u8],
    stop: &mut watch::Receiver<bool>,
) -> Result<bool> {
    let written = tokio::select! {
        biased;
        result = std::future::poll_fn(|cx| device.poll_send_packet(cx, packet)) => Some(result?),
        _ = wait_stop(stop) => None,
    };
    match written {
        Some(count) if count == packet.len() => Ok(true),
        Some(_) => Err(Error::Configuration(
            "TUN did not accept the complete packet",
        )),
        // The same poll just established Pending. The caller permanently closes
        // this device after lane closure and never retries this unaccepted packet.
        None => Ok(false),
    }
}

async fn forward_binary(
    device: &impl PacketDevice,
    lane: &mut impl PacketLane,
    lease: &AdmittedVpnSession,
    authority: &impl PacketAuthority,
    stop: &mut watch::Receiver<bool>,
    denied: &AtomicU64,
) -> Result<()> {
    let mut buffer = vec![0; usize::from(lease.network().mtu) + 1];
    let mut owner_check = tokio::time::Instant::now();
    loop {
        if stop_requested(stop) {
            return Ok(());
        }
        lease.check_active(now())?;
        if tokio::time::Instant::now() >= owner_check {
            authority.check().await?;
            owner_check = tokio::time::Instant::now() + Duration::from_secs(1);
        }
        if stop_requested(stop) {
            return Ok(());
        }
        // Drain at most one shared SDK batch. Pending means no packet was read;
        // no entered send/receive operation is abandoned to fabricate a batch.
        let outgoing = std::future::poll_fn(|cx| {
            let mut frames = Vec::with_capacity(MAX_PACKETS);
            for _ in 0..MAX_PACKETS {
                let length = match device.poll_packet(cx, &mut buffer) {
                    std::task::Poll::Pending => break,
                    std::task::Poll::Ready(Ok(length)) => length,
                    std::task::Poll::Ready(Err(error)) => {
                        return std::task::Poll::Ready(Err(Error::Io(error)));
                    }
                };
                if length == 0 || length > buffer.len() {
                    return std::task::Poll::Ready(Err(Error::Configuration(
                        "TUN returned an invalid packet length",
                    )));
                }
                match lease.encode(&buffer[..length], PacketDirection::ToClient, now()) {
                    Ok(frame) => frames.push(frame),
                    Err(centeral_sdk::vpn::VpnError::Permission) => record_denied_packet(denied),
                    Err(error) => return std::task::Poll::Ready(Err(Error::Admission(error))),
                }
            }
            std::task::Poll::Ready(Ok(frames))
        })
        .await?;
        // Never select/drop this entered exchange on Stop. Its original bounded
        // SDK operation finishes once, then the same lane is closed below.
        let incoming = lane
            .exchange(outgoing)
            .await
            .map_err(|_| Error::Prerequisite("Original incoming binary packet exchange failed"))?;
        if stop_requested(stop) {
            return Ok(());
        }
        lease.check_active(now())?;
        if tokio::time::Instant::now() >= owner_check {
            authority.check().await?;
            owner_check = tokio::time::Instant::now() + Duration::from_secs(1);
        }
        for frame in incoming {
            if stop_requested(stop) {
                return Ok(());
            }
            let packet = match lease.decode(
                lease.session_id(),
                &frame,
                PacketDirection::FromClient,
                now(),
            ) {
                Ok(packet) => packet,
                Err(centeral_sdk::vpn::VpnError::Permission) => {
                    record_denied_packet(denied);
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            if !settle_tun_write(device, packet, stop).await? {
                return Ok(());
            }
        }
    }
}

async fn forward_and_close(
    device: &impl PacketDevice,
    lane: &mut impl PacketLane,
    lease: &AdmittedVpnSession,
    authority: &impl PacketAuthority,
    stop: &mut watch::Receiver<bool>,
    denied: &AtomicU64,
) -> (Result<()>, Option<String>) {
    let terminal = forward_binary(device, lane, lease, authority, stop, denied).await;
    // This is only consumer closure, never a TUN/firewall/session cleanup receipt.
    let close_error = lane.close().await.err();
    (terminal, close_error)
}

fn next_setup_control(
    events: Vec<centeral_sdk::protocol::EventRecord>,
    session: &str,
    sequence: &mut u64,
) -> Result<Option<Control>> {
    for record in events {
        *sequence = (*sequence).max(record.sequence);
        match record.event {
            Event::SessionDatagram {
                session_id,
                payload,
            } if session_id == session => {
                // Pre-Ready IP data is not admitted. Once Ready is consumed, return
                // immediately so the binary reader starts at that exact prefix.
                if payload.starts_with(b"CVPC") {
                    return Ok(Some(Control::decode(&payload)?));
                }
            }
            Event::SessionChanged(value)
                if value.id == session && value.status != SessionStatus::Open =>
            {
                return Err(Error::Prerequisite("VPN peer session closed during setup"));
            }
            _ => {}
        }
    }
    Ok(None)
}

async fn negotiate_exit(
    client: &Client,
    lease: &AdmittedVpnSession,
    mut sequence: u64,
) -> Result<(u64, HostNegotiation)> {
    let mut negotiation =
        HostNegotiation::new(lease.network().clone(), lease.destination_policy())?;
    let deadline = tokio::time::sleep(Duration::from_secs(20));
    tokio::pin!(deadline);
    loop {
        lease.check_active(now())?;
        let events = tokio::select! {
            events = client.wait_events(sequence, 64, Duration::from_secs(1)) => events?,
            _ = &mut deadline => return Err(Error::Timeout("VPN peer setup")),
        };
        if let Some(control) = next_setup_control(events, lease.session_id(), &mut sequence)? {
            let reply = negotiation.handle(control)?;
            client
                .session_send_datagram(lease.session_id(), reply.encode()?)
                .await?;
            if matches!(reply, Control::Rejected { .. }) {
                return Err(Error::Admission(centeral_sdk::vpn::VpnError::Permission));
            }
            if negotiation.established() {
                return Ok((sequence, negotiation));
            }
        }
    }
}

async fn monitor_owner(
    client: &Client,
    expected_account: &str,
    lease: &AdmittedVpnSession,
) -> Result<()> {
    loop {
        check_owner(client, expected_account, lease).await?;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn check_owner(
    client: &Client,
    expected_account: &str,
    lease: &AdmittedVpnSession,
) -> Result<()> {
    lease.check_active(now())?;
    let (account, _) = client.identity().await?;
    if account != expected_account {
        return Err(Error::Prerequisite("VPN account changed"));
    }
    if !lease.matches_peer(&client.session_peer(lease.session_id()).await?) {
        return Err(Error::Prerequisite("VPN peer route changed"));
    }
    Ok(())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |value| value.as_secs())
}

fn valid_interface_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() < 16
        && name
            .bytes()
            .all(|value| value.is_ascii_alphanumeric() || value == b'_')
}

fn firewall_rules(journal: &ExitCleanupJournal, client: Ipv4Addr) -> String {
    // All interpolated fields are generated names or typed addresses. Rules are
    // one nftables transaction. Input from the client to the exit host itself
    // is denied; forwarding to the LAN is additionally governed by the lease.
    format!(
        "create table inet {} {{\n comment \"centeral:{}\"\n chain input {{ type filter hook input priority 0; policy accept; iif {} drop; }}\n chain forward {{ type filter hook forward priority 0; policy accept; iif {} ip saddr {} accept; iif {} drop; oif {} ip daddr {} ct state established,related accept; oif {} drop; }}\n chain nat {{ type nat hook postrouting priority srcnat; policy accept; iif {} ip saddr {} masquerade; }}\n}}\n",
        journal.table,
        journal.generation,
        journal.interface_index.expect("owned ifindex"),
        journal.interface_index.expect("owned ifindex"),
        client,
        journal.interface_index.expect("owned ifindex"),
        journal.interface_index.expect("owned ifindex"),
        client,
        journal.interface_index.expect("owned ifindex"),
        journal.interface_index.expect("owned ifindex"),
        client,
    )
}

fn ensure_pool_unoccupied(routes: &[u8], host: Ipv4Addr) -> Result<()> {
    let rows: Vec<serde_json::Value> = serde_json::from_slice(routes)
        .map_err(|_| Error::Configuration("ip returned invalid route JSON"))?;
    let pool = u32::from(host) & !3;
    for row in rows {
        let Some(destination) = row.get("dst").and_then(|value| value.as_str()) else {
            continue;
        };
        if destination == "default" {
            continue;
        }
        let (address, prefix) = destination.split_once('/').unwrap_or((destination, "32"));
        let address: Ipv4Addr = address
            .parse()
            .map_err(|_| Error::Configuration("unrecognized IPv4 route"))?;
        let prefix: u32 = prefix
            .parse()
            .map_err(|_| Error::Configuration("unrecognized route prefix"))?;
        if prefix > 32 {
            return Err(Error::Configuration("invalid route prefix"));
        }
        if prefix == 0 {
            continue;
        }
        let common = prefix.min(30);
        let mask = u32::MAX << (32 - common);
        if pool & mask == u32::from(address) & mask {
            return Err(Error::Configuration(
                "VPN client pool overlaps an existing route",
            ));
        }
    }
    Ok(())
}

fn create_journal(path: &Path, journal: &ExitCleanupJournal) -> Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    serde_json::to_writer(&mut file, journal).map_err(std::io::Error::other)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    Ok(())
}

fn replace_journal(path: &Path, journal: &ExitCleanupJournal) -> Result<()> {
    let mut random = [0u8; 8];
    getrandom::fill(&mut random)
        .map_err(|_| Error::Prerequisite("operating-system random source"))?;
    let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let temporary = path.with_extension(format!("{}.{suffix}.next", journal.generation));
    create_journal(&temporary, journal)?;
    std::fs::rename(&temporary, path)?;
    if let Some(parent) = path.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

async fn command(
    program: &Path,
    args: &[&str],
    input: Option<&[u8]>,
    operation: &'static str,
) -> Result<Vec<u8>> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let stdin = child.stdin.take();
    let mut stdout = child
        .stdout
        .take()
        .ok_or(Error::Configuration("command output is unavailable"))?
        .take(1024 * 1024 + 1);
    let mut stderr = child
        .stderr
        .take()
        .ok_or(Error::Configuration("command error output is unavailable"))?
        .take(8193);
    let mut out = Vec::new();
    let mut err = Vec::new();
    let joined = tokio::time::timeout(COMMAND_TIMEOUT, async {
        if let Some(input) = input {
            let mut stdin =
                stdin.ok_or_else(|| std::io::Error::other("command input is unavailable"))?;
            stdin.write_all(input).await?;
        }
        tokio::try_join!(
            child.wait(),
            stdout.read_to_end(&mut out),
            stderr.read_to_end(&mut err)
        )
    })
    .await;
    let status = match joined {
        Ok(Ok(result)) => result.0,
        Ok(Err(error)) => {
            child.kill().await?;
            child.wait().await?;
            return Err(Error::Io(error));
        }
        Err(_) => {
            // Only this directly owned command is terminated, then joined.
            child.kill().await?;
            child.wait().await?;
            return Err(Error::Timeout(operation));
        }
    };
    if !status.success() {
        return Err(Error::Command { operation });
    }
    if out.len() > 1024 * 1024 || err.len() > 8192 {
        return Err(Error::Configuration(
            "network command output exceeds its bound",
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_specific_route_prevents_pool_adoption() {
        let host = Ipv4Addr::new(100, 90, 0, 1);
        assert!(
            ensure_pool_unoccupied(br#"[{"dst":"default"},{"dst":"192.168.1.0/24"}]"#, host)
                .is_ok()
        );
        for route in ["100.64.0.0/10", "100.90.0.0/30", "100.90.0.2"] {
            let json = format!("[{{\"dst\":\"{route}\"}}]");
            assert!(ensure_pool_unoccupied(json.as_bytes(), host).is_err());
        }
    }

    #[test]
    fn firewall_owns_only_its_interface_and_generation() {
        let journal = ExitCleanupJournal {
            version: 1,
            generation: "ab".repeat(16),
            interface: "cvabababababab".into(),
            interface_index: Some(42),
            table: format!("centeral_vpn_{}", "ab".repeat(16)),
            phase: "preparing".into(),
            session_id: "one".into(),
            owner_pid: 1,
            owner_start_ticks: 1,
            owner_boot_id: "test".into(),
            host_dns_changed: false,
            global_forwarding_changed: false,
        };
        let rules = firewall_rules(&journal, Ipv4Addr::new(100, 90, 0, 2));
        assert!(!rules.contains("flush"));
        assert!(rules.contains("iif 42 drop"));
        assert!(!rules.contains("iifname"));
        assert!(rules.contains("ct state established,related accept"));
        assert!(rules.contains("comment \"centeral:abababababababababababababababab\""));
    }

    #[test]
    fn interrupted_journal_temporary_does_not_block_later_cleanup_record() {
        let mut random = [0; 16];
        getrandom::fill(&mut random).unwrap();
        let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let directory = std::env::temp_dir().join(format!(
            "centeral-vpn-journal-{}-{suffix}",
            std::process::id()
        ));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("lease.json");
        let mut journal = ExitCleanupJournal {
            version: 1,
            generation: "ab".repeat(16),
            interface: "tun42".into(),
            interface_index: Some(42),
            table: format!("centeral_vpn_{}", "ab".repeat(16)),
            phase: "ready".into(),
            session_id: "one".into(),
            owner_pid: 1,
            owner_start_ticks: 1,
            owner_boot_id: "test".into(),
            host_dns_changed: false,
            global_forwarding_changed: false,
        };
        create_journal(&path, &journal).unwrap();
        let interrupted = path.with_extension(format!("{}.next", journal.generation));
        std::fs::write(&interrupted, b"interrupted earlier write").unwrap();
        journal.phase = "closed".into();
        replace_journal(&path, &journal).unwrap();
        let saved: ExitCleanupJournal =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.phase, "closed");
        assert_eq!(
            std::fs::read(&interrupted).unwrap(),
            b"interrupted earlier write"
        );
        std::fs::remove_dir_all(directory).unwrap();
    }
}

#[cfg(test)]
#[path = "linux-direct-binary-tests.rs"]
mod binary_tests;
