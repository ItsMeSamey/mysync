//! Staged credential-free Linux helper backend. No SDK Client or account storage.
#![forbid(unsafe_code)]
use crate::protocol::*;
use crate::runner::{NetworkBackend, NetworkLease, ReserveResult};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::watch;
use tokio::time::Instant;
use tun_rs::{AsyncDevice, DeviceBuilder};
const IP: &str = "/usr/sbin/ip";
const NFT: &str = "/usr/sbin/nft";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
type Result<T> = std::result::Result<T, Error>;
#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("{0}")]
    Configuration(&'static str),
    #[error("{0}")]
    Prerequisite(&'static str),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("Network command failed: {operation}")]
    Command { operation: &'static str },
    #[error("Network command timed out: {0}")]
    Timeout(&'static str),
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminConfig {
    pub pool_base: Ipv4Addr,
    /// This first single-lease implementation scans at most 64 /30 candidates.
    pub pool_prefix: u8,
    pub max_lease_seconds: u32,
    #[serde(default)]
    pub ipv6_pool: Option<Ipv6Pool>,
}
impl AdminConfig {
    fn validate(&self) -> Result<()> {
        if self.ipv6_pool.is_some_and(|pool| pool.validate().is_err()) {
            return Err(Error::Configuration(
                "IPv6 pool must be aligned ULA /120 through /126",
            ));
        }
        let [a, b, _, _] = self.pool_base.octets();
        if !(24..=30).contains(&self.pool_prefix)
            || self.max_lease_seconds == 0
            || self.max_lease_seconds > MAX_LEASE_SECONDS
            || !(self.pool_base.is_private() || (a == 100 && (64..=127).contains(&b)))
        {
            return Err(Error::Configuration(
                "Invalid installed VPN helper configuration",
            ));
        }
        let mask = u32::MAX << (32 - self.pool_prefix);
        if u32::from(self.pool_base) & !mask != 0 {
            return Err(Error::Configuration("VPN pool must be a network address"));
        }
        Ok(())
    }
}
/// Construct only after inherited-socket/root/namespace verification at helper entry.
pub struct LinuxBackend {
    config: AdminConfig,
}
impl LinuxBackend {
    pub fn from_installed_configuration() -> io::Result<Self> {
        trusted_path(Path::new(CONFIG_PATH), false)?;
        crate::helper_setup::trusted_network_program(Path::new(IP))?;
        crate::helper_setup::trusted_network_program(Path::new(NFT))?;
        trusted_path(Path::new("/run"), true)?;
        match std::fs::create_dir(JOURNAL_DIRECTORY) {
            Ok(()) => {
                std::fs::set_permissions(
                    JOURNAL_DIRECTORY,
                    std::fs::Permissions::from_mode(0o700),
                )?;
                File::open("/run")?.sync_all()?;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        trusted_path(Path::new(JOURNAL_DIRECTORY), true)?;
        if std::fs::metadata(JOURNAL_DIRECTORY)?.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "VPN journal directory must be private to the administrator",
            ));
        }
        let mut bytes = Vec::new();
        File::open(CONFIG_PATH)?
            .take(8193)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 8192 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "VPN configuration exceeds its bound",
            ));
        }
        let config: AdminConfig = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        config.validate().map_err(io::Error::other)?;
        Ok(Self { config })
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExitCleanupJournal {
    version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    request_nonce: Option<[u8; 16]>,
    generation: String,
    interface: String,
    interface_index: Option<u32>,
    table: String,
    phase: String,
    invoking_uid: u32,
    lease_id: LeaseId,
    host: Ipv4Addr,
    client: Ipv4Addr,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ipv6: Option<Ipv6Lease>,
    owner_pid: u32,
    owner_start_ticks: u64,
    owner_boot_id: String,
    namespace_device: u64,
    namespace_inode: u64,
    firewall_attempted: bool,
    host_dns_changed: bool,
    global_forwarding_changed: bool,
}
pub struct LinuxLease {
    offer: NetworkOffer,
    // Keep allocator ownership through every failed cleanup retry.
    _allocator: File,
    device: Option<AsyncDevice>,
    journal: ExitCleanupJournal,
    journal_path: PathBuf,
    firewall_removed: bool,
}
impl NetworkBackend for LinuxBackend {
    type Lease = LinuxLease;
    fn max_lease_seconds(&self) -> u32 {
        self.config.max_lease_seconds
    }
    async fn reserve(
        &mut self,
        user: InvokingUser,
        request: OpenRequest,
    ) -> ReserveResult<LinuxLease> {
        match reserve(&self.config, user, request).await {
            Ok(lease) => ReserveResult::Reserved(lease),
            Err(code) => ReserveResult::Failed {
                code,
                cleanup: None,
            },
        }
    }
}
async fn reserve(
    config: &AdminConfig,
    user: InvokingUser,
    request: OpenRequest,
) -> std::result::Result<LinuxLease, FailureCode> {
    request
        .validate(request.access, config.max_lease_seconds)
        .map_err(|_| FailureCode::InvalidRequest)?;
    if std::fs::read_to_string("/proc/sys/net/ipv4/ip_forward")
        .map_err(|_| FailureCode::CapabilityUnavailable)?
        .trim()
        != "1"
    {
        return Err(FailureCode::ForwardingDisabled);
    }
    if request.ipv6 {
        if config.ipv6_pool.is_none() {
            return Err(FailureCode::PolicyRejected);
        }
        if std::fs::read_to_string("/proc/sys/net/ipv6/conf/all/forwarding")
            .map_err(|_| FailureCode::CapabilityUnavailable)?
            .trim()
            != "1"
        {
            return Err(FailureCode::ForwardingDisabled);
        }
    }
    if !std::fs::metadata("/dev/net/tun")
        .map_err(|_| FailureCode::CapabilityUnavailable)?
        .file_type()
        .is_char_device()
    {
        return Err(FailureCode::CapabilityUnavailable);
    }
    let lock_path = Path::new(JOURNAL_DIRECTORY).join("allocator.lock");
    let allocator = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(lock_path)
        .map_err(|_| FailureCode::CapabilityUnavailable)?;
    let metadata = allocator
        .metadata()
        .map_err(|_| FailureCode::CapabilityUnavailable)?;
    if metadata.uid() != 0 || !metadata.is_file() || metadata.permissions().mode() & 0o077 != 0 {
        return Err(FailureCode::CapabilityUnavailable);
    }
    rustix::fs::flock(
        &allocator,
        rustix::fs::FlockOperation::NonBlockingLockExclusive,
    )
    .map_err(|_| FailureCode::PoolUnavailable)?;
    // Same allocator lock also protects client policy. Never ignore a departed
    // client's unresolved routes/DNS/marks merely because its PID is absent.
    crate::route_executor::allocation::ensure_no_pending_client_allocations()
        .map_err(|_| FailureCode::CleanupPending)?;
    reconcile_previous(user).await?;
    // Current first slice owns one system-wide lease. Never take another helper's allocator lock.
    let routes = command(
        Path::new(IP),
        &["-j", "-4", "route", "show", "table", "all"],
        None,
        "inspect routes",
    )
    .await
    .map_err(|_| FailureCode::PoolUnavailable)?;
    // A default-disabled IPv4 caller never reads or allocates an IPv6 pool.
    let ipv6 = if request.ipv6 {
        let pool = config.ipv6_pool.ok_or(FailureCode::PolicyRejected)?;
        let routes6 = command(
            Path::new(IP),
            &["-j", "-6", "route", "show", "table", "all"],
            None,
            "inspect IPv6 routes",
        )
        .await
        .map_err(|_| FailureCode::PoolUnavailable)?;
        select_ipv6_lease(Some(pool), &request, &routes6)?
    } else {
        None
    };
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).map_err(|_| FailureCode::SetupFailed)?;
    let generation: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let mut selected = None;
    for index in 0..(1u32 << (30 - config.pool_prefix)) {
        let host = Ipv4Addr::from(u32::from(config.pool_base) + index * 4 + 1);
        if ensure_pool_unoccupied(&routes, host).is_err() {
            continue;
        }
        let offer = NetworkOffer {
            request_nonce: request.request_nonce,
            lease_id: LeaseId(random),
            invoking_uid: user.uid(),
            host,
            client: Ipv4Addr::from(u32::from(host) + 1),
            ipv6,
            mtu: request.mtu,
            dns: request.dns.clone(),
            dns_service: request.dns_service.clone(),
            access: request.access,
            lifetime_seconds: request.lifetime_seconds,
        };
        if offer.validate(&request, user.uid()).is_ok() {
            selected = Some(offer);
            break;
        }
    }
    let offer = selected.ok_or(FailureCode::PoolUnavailable)?;
    let namespace =
        std::fs::metadata("/proc/self/ns/net").map_err(|_| FailureCode::CapabilityUnavailable)?;
    let journal = ExitCleanupJournal {
        version: if offer.ipv6.is_some() { 3 } else { 2 },
        request_nonce: Some(request.request_nonce),
        generation: generation.clone(),
        interface: String::new(),
        interface_index: None,
        table: format!("centeral_vpn_{generation}"),
        phase: "reserved".into(),
        invoking_uid: user.uid(),
        lease_id: offer.lease_id,
        host: offer.host,
        client: offer.client,
        ipv6: offer.ipv6,
        owner_pid: std::process::id(),
        owner_start_ticks: process_start(std::process::id())
            .map_err(|_| FailureCode::SetupFailed)?
            .ok_or(FailureCode::SetupFailed)?,
        owner_boot_id: std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .map_err(|_| FailureCode::SetupFailed)?
            .trim()
            .into(),
        namespace_device: namespace.dev(),
        namespace_inode: namespace.ino(),
        firewall_attempted: false,
        host_dns_changed: false,
        global_forwarding_changed: false,
    };
    let journal_path = Path::new(JOURNAL_DIRECTORY).join(format!("{generation}.json"));
    // No network object exists before this durable reservation record succeeds.
    create_journal(&journal_path, &journal).map_err(|_| FailureCode::SetupFailed)?;
    File::open(JOURNAL_DIRECTORY)
        .and_then(|file| file.sync_all())
        .map_err(|_| FailureCode::SetupFailed)?;
    Ok(LinuxLease {
        offer,
        _allocator: allocator,
        device: None,
        journal,
        journal_path,
        firewall_removed: true,
    })
}
/// Normal authorized startup may settle only the same invoking user's departed
/// helper. No live process, unrelated UID, reused interface or namespace is adopted.
async fn reconcile_previous(user: InvokingUser) -> std::result::Result<(), FailureCode> {
    let namespace =
        std::fs::metadata("/proc/self/ns/net").map_err(|_| FailureCode::CapabilityUnavailable)?;
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map_err(|_| FailureCode::CapabilityUnavailable)?;
    let entries = std::fs::read_dir(JOURNAL_DIRECTORY).map_err(|_| FailureCode::CleanupPending)?;
    for entry in entries {
        let entry = entry.map_err(|_| FailureCode::CleanupPending)?;
        let path = entry.path();
        if path.extension().and_then(|v| v.to_str()) != Some("json") {
            continue;
        }
        let metadata = std::fs::symlink_metadata(&path).map_err(|_| FailureCode::CleanupPending)?;
        if !metadata.is_file() || metadata.uid() != 0 || metadata.permissions().mode() & 0o077 != 0
        {
            return Err(FailureCode::CleanupPending);
        }
        let mut bytes = Vec::new();
        File::open(&path)
            .and_then(|file| file.take(8193).read_to_end(&mut bytes))
            .map_err(|_| FailureCode::CleanupPending)?;
        if bytes.len() > 8192 {
            return Err(FailureCode::CleanupPending);
        }
        let journal: ExitCleanupJournal =
            serde_json::from_slice(&bytes).map_err(|_| FailureCode::CleanupPending)?;
        validate_cleanup_journal(&path, &journal)?;
        if journal.phase == "closed" {
            continue;
        }
        reconcile_departed_journal(user, &path, journal, &namespace, &boot).await?;
    }
    Ok(())
}

fn cancellation(
    stop: &watch::Receiver<Option<FailureCode>>,
    deadline: Instant,
) -> std::result::Result<(), FailureCode> {
    if let Some(code) = *stop.borrow() {
        return Err(code);
    }
    if Instant::now() >= deadline {
        return Err(FailureCode::LeaseExpired);
    }
    Ok(())
}
impl NetworkLease for LinuxLease {
    fn offer(&self) -> &NetworkOffer {
        &self.offer
    }
    async fn activate(
        &mut self,
        stop: watch::Receiver<Option<FailureCode>>,
        deadline: Instant,
    ) -> std::result::Result<(), FailureCode> {
        if self.device.is_some() || self.journal.phase != "reserved" {
            return Err(FailureCode::InvalidRequest);
        }
        cancellation(&stop, deadline)?;
        let routes = command(
            Path::new(IP),
            &["-j", "-4", "route", "show", "table", "all"],
            None,
            "recheck routes",
        )
        .await
        .map_err(|_| FailureCode::PoolUnavailable)?;
        ensure_pool_unoccupied(&routes, self.offer.host)
            .map_err(|_| FailureCode::PoolUnavailable)?;
        if let Some(pair) = self.offer.ipv6 {
            let routes6 = command(
                Path::new(IP),
                &["-j", "-6", "route", "show", "table", "all"],
                None,
                "recheck IPv6 routes",
            )
            .await
            .map_err(|_| FailureCode::PoolUnavailable)?;
            ensure_ipv6_pool_unoccupied(&routes6, pair.host)
                .map_err(|_| FailureCode::PoolUnavailable)?;
        }
        cancellation(&stop, deadline)?;
        let device = DeviceBuilder::new()
            .mtu(self.offer.mtu)
            .ipv4(self.offer.host, 30, None)
            .packet_information(false)
            .enable(false)
            .build_async()
            .map_err(|_| FailureCode::CapabilityUnavailable)?;
        self.device = Some(device);
        let device = self.device.as_ref().expect("owned TUN");
        self.journal.interface = device.name().map_err(|_| FailureCode::SetupFailed)?;
        self.journal.interface_index =
            Some(device.if_index().map_err(|_| FailureCode::SetupFailed)?);
        if !valid_interface_name(&self.journal.interface) {
            return Err(FailureCode::SetupFailed);
        }
        self.journal.phase = "tun-created".into();
        replace_journal(&self.journal_path, &self.journal).map_err(|_| FailureCode::SetupFailed)?;
        cancellation(&stop, deadline)?;
        if let Some(pair) = self.offer.ipv6 {
            // Retain the TUN and original journal before second-family dispatch. This
            // one-shot Activate cannot replay a partial address operation. The TUN is
            // point-to-point and its exact assigned pair does not use neighbor discovery.
            self.journal.phase = "address6-dispatch-pending".into();
            replace_journal(&self.journal_path, &self.journal)
                .map_err(|_| FailureCode::SetupFailed)?;
            let address = format!("{}/126", pair.host);
            command(
                Path::new(IP),
                &[
                    "-6",
                    "address",
                    "add",
                    &address,
                    "dev",
                    &self.journal.interface,
                    "nodad",
                ],
                None,
                "configure owned IPv6 address",
            )
            .await
            .map_err(|_| FailureCode::SetupFailed)?;
            let observed = command(
                Path::new(IP),
                &[
                    "-j",
                    "-6",
                    "address",
                    "show",
                    "dev",
                    &self.journal.interface,
                ],
                None,
                "read back owned IPv6 address",
            )
            .await
            .map_err(|_| FailureCode::SetupFailed)?;
            if !owned_ipv6_address_ready(&observed, &self.journal)
                .map_err(|_| FailureCode::SetupFailed)?
            {
                return Err(FailureCode::SetupFailed);
            }
        }
        cancellation(&stop, deadline)?;
        self.journal.phase = "firewall-dispatch-pending".into();
        self.journal.firewall_attempted = true;
        self.firewall_removed = false;
        replace_journal(&self.journal_path, &self.journal).map_err(|_| FailureCode::SetupFailed)?;
        let rules = firewall_rules(&self.journal, &self.offer);
        command(
            Path::new(NFT),
            &["-f", "-"],
            Some(rules.as_bytes()),
            "create exit firewall",
        )
        .await
        .map_err(|_| FailureCode::SetupFailed)?;
        cancellation(&stop, deadline)?;
        self.device
            .as_ref()
            .expect("owned TUN")
            .enabled(true)
            .map_err(|_| FailureCode::SetupFailed)?;
        self.journal.phase = "ready".into();
        replace_journal(&self.journal_path, &self.journal).map_err(|_| FailureCode::SetupFailed)?;
        cancellation(&stop, deadline)
    }
    async fn recv(&self, packet: &mut [u8]) -> io::Result<usize> {
        self.device
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "VPN lease is not active"))?
            .recv(packet)
            .await
    }
    async fn send(&self, packet: &[u8]) -> io::Result<usize> {
        validate_packet(packet, &self.offer, true).map_err(io::Error::other)?;
        self.device
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "VPN lease is not active"))?
            .send(packet)
            .await
    }
    async fn shutdown(&mut self) -> CleanupOutcome {
        self.device.take();
        self.journal.phase = "tun-closed-cleanup-pending".into();
        let _ = replace_journal(&self.journal_path, &self.journal);
        if !self.firewall_removed {
            self.firewall_removed = remove_owned_firewall(Path::new(NFT), &self.journal)
                .await
                .is_ok();
        }
        let route_absent = owned_route_absent(&self.journal).await.unwrap_or(false);
        let journal_finalized = if self.firewall_removed && route_absent {
            self.journal.phase = "closed".into();
            replace_journal(&self.journal_path, &self.journal).is_ok()
        } else {
            false
        };
        CleanupOutcome {
            packet_workers_joined: true,
            tun_closed: self.device.is_none(),
            owned_firewall_removed: self.firewall_removed,
            connected_route_absent: route_absent,
            journal_finalized,
        }
    }
}
async fn owned_route_absent(journal: &ExitCleanupJournal) -> Result<bool> {
    if journal.interface.is_empty() {
        return Ok(true);
    }
    let links = command(
        Path::new(IP),
        &["-j", "link", "show"],
        None,
        "confirm owned link removal",
    )
    .await?;
    let links: Vec<serde_json::Value> = serde_json::from_slice(&links)
        .map_err(|_| Error::Configuration("ip returned invalid link JSON"))?;
    let old_link = has_owned_link(&links, journal);
    if !old_link {
        return Ok(true);
    }
    let routes = command(
        Path::new(IP),
        &["-j", "-4", "route", "show", "table", "all"],
        None,
        "confirm owned route removal",
    )
    .await?;
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&routes)
        .map_err(|_| Error::Configuration("ip returned invalid route JSON"))?;
    if has_owned_route(&rows, journal) {
        return Ok(false);
    }
    if journal.ipv6.is_some() {
        let routes6 = command(
            Path::new(IP),
            &["-j", "-6", "route", "show", "table", "all"],
            None,
            "confirm owned IPv6 route removal",
        )
        .await?;
        let rows6: Vec<serde_json::Value> = serde_json::from_slice(&routes6)
            .map_err(|_| Error::Configuration("ip returned invalid IPv6 route JSON"))?;
        if has_owned_ipv6_route(&rows6, journal) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn has_owned_link(links: &[serde_json::Value], journal: &ExitCleanupJournal) -> bool {
    links.iter().any(|link| {
        link.get("ifindex").and_then(|value| value.as_u64())
            == journal.interface_index.map(u64::from)
            && link.get("ifname").and_then(|value| value.as_str())
                == Some(journal.interface.as_str())
    })
}

fn has_owned_route(rows: &[serde_json::Value], journal: &ExitCleanupJournal) -> bool {
    let network = Ipv4Addr::from(u32::from(journal.host) & !3);
    let broadcast = Ipv4Addr::from(u32::from(journal.host) | 3);
    let destinations = [
        format!("{network}/30"),
        journal.host.to_string(),
        network.to_string(),
        broadcast.to_string(),
    ];
    rows.iter().any(|row| {
        row.get("dev").and_then(|v| v.as_str()) == Some(journal.interface.as_str())
            && row
                .get("dst")
                .and_then(|v| v.as_str())
                .is_some_and(|destination| destinations.iter().any(|owned| owned == destination))
    })
}

fn has_owned_ipv6_route(rows: &[serde_json::Value], journal: &ExitCleanupJournal) -> bool {
    let Some(pair) = journal.ipv6 else {
        return false;
    };
    let network = Ipv6Addr::from(u128::from(pair.host) & !3);
    rows.iter().any(|row| {
        row.get("dev").and_then(|v| v.as_str()) == Some(journal.interface.as_str())
            && row
                .get("dst")
                .and_then(|v| v.as_str())
                .is_some_and(|destination| {
                    let (address, prefix) =
                        destination.split_once('/').unwrap_or((destination, "128"));
                    match (address.parse::<Ipv6Addr>(), prefix.parse::<u8>()) {
                        (Ok(address), Ok(126)) => address == network,
                        (Ok(address), Ok(128)) => address == pair.host || address == network,
                        _ => false,
                    }
                })
    })
}

fn owned_ipv6_address_ready(bytes: &[u8], journal: &ExitCleanupJournal) -> Result<bool> {
    let Some(pair) = journal.ipv6 else {
        return Ok(false);
    };
    let links: Vec<serde_json::Value> = serde_json::from_slice(bytes)
        .map_err(|_| Error::Configuration("ip returned invalid IPv6 address JSON"))?;
    Ok(links
        .iter()
        .filter(|link| {
            link.get("ifname").and_then(|v| v.as_str()) == Some(journal.interface.as_str())
                && link.get("ifindex").and_then(|v| v.as_u64())
                    == journal.interface_index.map(u64::from)
        })
        .any(|link| {
            link.get("addr_info")
                .and_then(|v| v.as_array())
                .is_some_and(|addresses| {
                    addresses.iter().any(|address| {
                        address.get("family").and_then(|v| v.as_str()) == Some("inet6")
                            && address
                                .get("local")
                                .and_then(|v| v.as_str())
                                .and_then(|v| v.parse::<Ipv6Addr>().ok())
                                == Some(pair.host)
                            && address.get("prefixlen").and_then(|v| v.as_u64()) == Some(126)
                            && !address
                                .get("tentative")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false)
                            && !address
                                .get("dadfailed")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false)
                            && !address.get("flags").and_then(|v| v.as_array()).is_some_and(
                                |flags| {
                                    flags.iter().any(|flag| {
                                        matches!(flag.as_str(), Some("tentative" | "dadfailed"))
                                    })
                                },
                            )
                    })
                })
        }))
}

fn trusted_path(path: &Path, directory: bool) -> io::Result<()> {
    for item in path.ancestors() {
        let metadata = std::fs::symlink_metadata(item)?;
        if metadata.uid() != 0
            || metadata.permissions().mode() & 0o022 != 0
            || metadata.file_type().is_symlink()
            || (item == path
                && if directory {
                    !metadata.is_dir()
                } else {
                    !metadata.is_file()
                })
            || (item != path && !metadata.is_dir())
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "VPN helper installation is not administrator-owned",
            ));
        }
    }
    Ok(())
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

fn valid_interface_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() < 16
        && name
            .bytes()
            .all(|value| value.is_ascii_alphanumeric() || value == b'_')
}

fn firewall_rules(journal: &ExitCleanupJournal, offer: &NetworkOffer) -> String {
    // All values are generated names or validated typed addresses. Only this owned
    // interface is affected. Existing host chains can still deny these packets.
    let index = journal.interface_index.expect("owned ifindex");
    let client = offer.client;
    let mut dns_out = String::new();
    if let Some(service) = &offer.dns_service {
        for address in &service.resolver_addresses {
            match address {
                std::net::IpAddr::V4(address) => {
                    for protocol in ["tcp", "udp"] {
                        dns_out.push_str(&format!("iif {index} ip saddr {client} ip daddr {address} ip frag-off & 0xbfff == 0 {protocol} dport 53 accept; "));
                    }
                }
                std::net::IpAddr::V6(address) => {
                    if let Some(pair) = offer.ipv6 {
                        for protocol in ["tcp", "udp"] {
                            dns_out.push_str(&format!("iif {index} ip6 saddr {} ip6 daddr {address} ip6 nexthdr {protocol} {protocol} dport 53 accept; ", pair.client));
                        }
                    }
                }
            }
        }
    }
    // These sets mirror ExitDestinationPolicy::allows. Public anycast .9/.10
    // remain usable; their early accept does not bypass an owned input-chain drop.
    let unusable = "0.0.0.0/8, 127.0.0.0/8, 169.254.0.0/16, 224.0.0.0/4, 240.0.0.0/4";
    let mut outgoing = format!("iif {index} ip saddr != {client} drop; {dns_out}");
    outgoing.push_str(&format!("iif {index} ip daddr {{ {unusable} }} drop; "));
    if offer.access == Access::InternetOnly {
        outgoing.push_str(&format!("iif {index} ip daddr {{ 192.0.0.9, 192.0.0.10 }} accept; iif {index} ip daddr {{ 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 100.64.0.0/10, 192.0.0.0/24, 192.0.2.0/24, 198.18.0.0/15, 198.51.100.0/24, 203.0.113.0/24 }} drop; "));
    }
    outgoing.push_str(&format!("iif {index} ip saddr {client} accept; "));
    let mut return6 = String::new();
    let mut nat6 = String::new();
    if let Some(pair) = offer.ipv6 {
        let client6 = pair.client;
        outgoing.push_str(&format!("iif {index} ip6 saddr != {client6} drop; iif {index} ip6 daddr {{ ::/128, ::1/128, fe80::/10, ff00::/8, ::ffff:0:0/96 }} drop; "));
        if offer.access == Access::InternetOnly {
            outgoing.push_str(&format!(
                "iif {index} ip6 daddr != 2000::/3 drop; iif {index} ip6 daddr 2001:db8::/32 drop; "
            ));
        }
        outgoing.push_str(&format!("iif {index} ip6 saddr {client6} accept; "));
        return6 = format!("oif {index} ip6 daddr {client6} ct state established,related accept; ");
        nat6 = format!("iif {index} ip6 saddr {client6} masquerade; ");
    }
    outgoing.push_str(&format!("iif {index} drop; "));
    format!(
        "create table inet {} {{\n comment \"centeral:{}\"\n chain input {{ type filter hook input priority 0; policy accept; {dns_out}iif {index} drop; }}\n chain forward {{ type filter hook forward priority 0; policy accept; {outgoing}oif {index} ip daddr {client} ct state established,related accept; {return6}oif {index} drop; }}\n chain nat {{ type nat hook postrouting priority srcnat; policy accept; iif {index} ip saddr {client} masquerade; {nat6}}}\n}}\n",
        journal.table, journal.generation,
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

fn select_ipv6_lease(
    pool: Option<Ipv6Pool>,
    request: &OpenRequest,
    routes: &[u8],
) -> std::result::Result<Option<Ipv6Lease>, FailureCode> {
    if !request.ipv6 {
        return Ok(None);
    }
    let pool = pool.ok_or(FailureCode::PolicyRejected)?;
    pool.validate().map_err(|_| FailureCode::PolicyRejected)?;
    for index in 0..(1u128 << (126 - pool.prefix)) {
        let host = Ipv6Addr::from(u128::from(pool.base) + index * 4 + 1);
        let pair = Ipv6Lease {
            host,
            client: Ipv6Addr::from(u128::from(host) + 1),
        };
        if ensure_ipv6_pool_unoccupied(routes, host).is_ok()
            && !request.dns.contains(&pair.host.into())
            && !request.dns.contains(&pair.client.into())
        {
            return Ok(Some(pair));
        }
    }
    Err(FailureCode::PoolUnavailable)
}

fn ensure_ipv6_pool_unoccupied(routes: &[u8], host: Ipv6Addr) -> Result<()> {
    let rows: Vec<serde_json::Value> = serde_json::from_slice(routes)
        .map_err(|_| Error::Configuration("ip returned invalid IPv6 route JSON"))?;
    let pool = u128::from(host) & !3;
    for row in rows {
        let Some(destination) = row.get("dst").and_then(|value| value.as_str()) else {
            continue;
        };
        if destination == "default" {
            continue;
        }
        let (address, prefix) = destination.split_once('/').unwrap_or((destination, "128"));
        let address: Ipv6Addr = address
            .parse()
            .map_err(|_| Error::Configuration("unrecognized IPv6 route"))?;
        let prefix: u8 = prefix
            .parse()
            .map_err(|_| Error::Configuration("unrecognized IPv6 prefix"))?;
        if prefix > 128 {
            return Err(Error::Configuration("invalid IPv6 prefix"));
        }
        if prefix == 0 {
            continue;
        }
        let mask = u128::MAX << (128 - prefix.min(126));
        if pool & mask == u128::from(address) & mask {
            return Err(Error::Configuration(
                "VPN IPv6 pool overlaps an existing route",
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
    let program = crate::helper_setup::trusted_network_program(program)?;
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
mod platform_tests {
    use super::*;

    fn journal() -> ExitCleanupJournal {
        ExitCleanupJournal {
            version: 1,
            request_nonce: None,
            generation: "ab".repeat(16),
            interface: "tun7".into(),
            interface_index: Some(17),
            table: format!("centeral_vpn_{}", "ab".repeat(16)),
            phase: "tun-closed-cleanup-pending".into(),
            invoking_uid: 1000,
            lease_id: LeaseId([1; 16]),
            host: "100.90.0.1".parse().unwrap(),
            client: "100.90.0.2".parse().unwrap(),
            ipv6: None,
            owner_pid: 1,
            owner_start_ticks: 1,
            owner_boot_id: "fixture".into(),
            namespace_device: 1,
            namespace_inode: 1,
            firewall_attempted: true,
            host_dns_changed: false,
            global_forwarding_changed: false,
        }
    }

    #[test]
    fn reused_name_does_not_adopt_an_unrelated_link_or_route() {
        let journal = journal();
        assert!(!has_owned_link(
            &[serde_json::json!({"ifname":"tun7", "ifindex":99})],
            &journal
        ));
        assert!(has_owned_link(
            &[serde_json::json!({"ifname":"tun7", "ifindex":17})],
            &journal
        ));
        assert!(!has_owned_route(
            &[serde_json::json!({"dev":"tun7", "dst":"10.0.0.0/24"})],
            &journal
        ));
        assert!(has_owned_route(
            &[serde_json::json!({"dev":"tun7", "dst":"100.90.0.0/30"})],
            &journal
        ));
        assert!(!has_owned_route(
            &[serde_json::json!({"dev":"foreign", "dst":"100.90.0.0/30"})],
            &journal
        ));
    }

    #[test]
    fn installed_pool_must_be_bounded_aligned_and_private() {
        let mut config = AdminConfig {
            pool_base: "100.90.0.0".parse().unwrap(),
            pool_prefix: 24,
            max_lease_seconds: 600,
            ipv6_pool: None,
        };
        assert!(config.validate().is_ok());
        config.pool_base = "100.90.0.1".parse().unwrap();
        assert!(config.validate().is_err());
        config.pool_base = "8.8.8.0".parse().unwrap();
        assert!(config.validate().is_err());
        config.pool_base = "10.0.0.0".parse().unwrap();
        config.pool_prefix = 16;
        assert!(config.validate().is_err());
        config.pool_prefix = 30;
        config.max_lease_seconds = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn reservation_never_adopts_an_existing_route() {
        let host = "100.90.0.1".parse().unwrap();
        assert!(
            ensure_pool_unoccupied(br#"[{"dst":"default"},{"dst":"10.0.0.0/24"}]"#, host).is_ok()
        );
        for destination in ["100.64.0.0/10", "100.90.0.0/30", "100.90.0.2"] {
            let routes = serde_json::to_vec(&vec![serde_json::json!({"dst":destination})]).unwrap();
            assert!(ensure_pool_unoccupied(&routes, host).is_err());
        }
    }
    #[test]
    fn firewall_dns_exception_is_owned_exact_and_precedes_private_denial() {
        let mut offer = NetworkOffer {
            request_nonce: [1; 16],
            lease_id: LeaseId([9; 16]),
            invoking_uid: 1000,
            host: "100.90.0.1".parse().unwrap(),
            client: "100.90.0.2".parse().unwrap(),
            ipv6: None,
            mtu: 1280,
            dns: vec!["192.168.1.1".parse().unwrap()],
            dns_service: Some(centeral_sdk::vpn::DnsServiceCapability {
                mode: Default::default(),
                resolver_addresses: vec!["192.168.1.1".parse().unwrap()],
            }),
            access: Access::InternetOnly,
            lifetime_seconds: 600,
        };
        let rules = firewall_rules(&journal(), &offer);
        for protocol in ["tcp", "udp"] {
            let exact = format!(
                "iif 17 ip saddr 100.90.0.2 ip daddr 192.168.1.1 ip frag-off & 0xbfff == 0 {protocol} dport 53 accept;"
            );
            assert_eq!(rules.matches(&exact).count(), 2); // input and forwarding, never unrelated interfaces
        }
        assert!(rules.find("dport 53 accept").unwrap() < rules.find("192.168.0.0/16").unwrap());
        assert!(rules.contains("iif 17 drop;"));
        assert!(rules.find("192.0.0.9, 192.0.0.10").unwrap() < rules.find("192.0.0.0/24").unwrap());
        offer.dns_service = None;
        assert!(!firewall_rules(&journal(), &offer).contains("dport 53"));
        offer.access = Access::InternetAndPrivateNetworks;
        let rules = firewall_rules(&journal(), &offer);
        assert!(!rules.contains("192.168.0.0/16"));
        assert!(rules.contains("240.0.0.0/4"));
        assert!(rules.contains("iif 17 drop;"));
    }

    fn dual_offer() -> NetworkOffer {
        NetworkOffer {
            request_nonce: [7; 16],
            lease_id: LeaseId([9; 16]),
            invoking_uid: 1000,
            host: "100.90.0.1".parse().unwrap(),
            client: "100.90.0.2".parse().unwrap(),
            ipv6: Some(Ipv6Lease {
                host: "fd12::1".parse().unwrap(),
                client: "fd12::2".parse().unwrap(),
            }),
            mtu: 1280,
            dns: vec!["1.1.1.1".parse().unwrap()],
            dns_service: None,
            access: Access::InternetOnly,
            lifetime_seconds: 600,
        }
    }
    #[test]
    fn optional_ipv6_admin_pool_preserves_default_and_validates_bounded_ula() {
        let old =
            serde_json::json!({"pool_base":"100.90.0.0","pool_prefix":24,"max_lease_seconds":600});
        let config: AdminConfig = serde_json::from_value(old.clone()).unwrap();
        config.validate().unwrap();
        assert!(config.ipv6_pool.is_none());
        for prefix in [120, 126] {
            let mut value = old.clone();
            value["ipv6_pool"] = serde_json::json!({"base":"fd12::","prefix":prefix});
            serde_json::from_value::<AdminConfig>(value)
                .unwrap()
                .validate()
                .unwrap();
        }
        for (base, prefix) in [
            ("fd12::1", 126),
            ("2001:4860::", 126),
            ("fd12::", 119),
            ("fd12::", 127),
        ] {
            let mut value = old.clone();
            value["ipv6_pool"] = serde_json::json!({"base":base,"prefix":prefix});
            assert!(
                serde_json::from_value::<AdminConfig>(value)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
    }
    #[test]
    fn ipv6_allocation_requires_opt_in_and_skips_routes_and_dns_aliases() {
        let pool = Ipv6Pool {
            base: "fd12::".parse().unwrap(),
            prefix: 120,
        };
        let mut request = OpenRequest {
            request_nonce: [7; 16],
            access: Access::InternetOnly,
            mtu: 1280,
            lifetime_seconds: 600,
            ipv6: false,
            dns: vec!["1.1.1.1".parse().unwrap()],
            dns_service: None,
        };
        assert!(
            select_ipv6_lease(Some(pool), &request, b"not inspected for default request")
                .unwrap()
                .is_none()
        );
        request.ipv6 = true;
        assert!(matches!(
            select_ipv6_lease(None, &request, b"[]"),
            Err(FailureCode::PolicyRejected)
        ));
        let routes = br#"[{"dst":"default"},{"dst":"fd12::/126"}]"#;
        let pair = select_ipv6_lease(Some(pool), &request, routes)
            .unwrap()
            .unwrap();
        assert_eq!(pair.host, "fd12::5".parse::<Ipv6Addr>().unwrap());
        request.dns.push(pair.host.into());
        let next = select_ipv6_lease(Some(pool), &request, routes)
            .unwrap()
            .unwrap();
        assert_eq!(next.host, "fd12::9".parse::<Ipv6Addr>().unwrap());
        assert!(matches!(
            select_ipv6_lease(Some(pool), &request, br#"[{"dst":"fd12::/64"}]"#),
            Err(FailureCode::PoolUnavailable)
        ));
        assert!(matches!(
            select_ipv6_lease(Some(pool), &request, b"invalid"),
            Err(FailureCode::PoolUnavailable)
        ));
    }
    #[test]
    fn dual_journal_preserves_legacy_recovery_and_retains_second_family_cleanup() {
        let mut old = journal();
        old.lease_id = LeaseId([0xab; 16]);
        let path = PathBuf::from(format!("{}.json", old.generation));
        let legacy = serde_json::to_value(&old).unwrap();
        assert!(legacy.get("ipv6").is_none());
        let mut value: ExitCleanupJournal = serde_json::from_value(legacy).unwrap();
        validate_cleanup_journal(&path, &value).unwrap();
        value.version = 2;
        value.request_nonce = Some([7; 16]);
        validate_cleanup_journal(&path, &value).unwrap();
        value.version = 3;
        value.ipv6 = dual_offer().ipv6;
        validate_cleanup_journal(&path, &value).unwrap();
        value.phase = "address6-dispatch-pending".into(); // second family uncertain, not a closed lease
        let rows = vec![serde_json::json!({"dev":"tun7","dst":"fd12::/126"})];
        assert!(has_owned_ipv6_route(&rows, &value));
        assert!(!has_owned_route(&rows, &value));
        let outcome = CleanupOutcome {
            packet_workers_joined: true,
            tun_closed: true,
            owned_firewall_removed: true,
            connected_route_absent: !has_owned_ipv6_route(&rows, &value),
            journal_finalized: false,
        };
        assert!(!outcome.complete());
        assert!(!has_owned_ipv6_route(
            &[serde_json::json!({"dev":"other","dst":"fd12::/126"})],
            &value
        ));
        assert!(!has_owned_ipv6_route(&[], &value));
        value.version = 2;
        assert!(validate_cleanup_journal(&path, &value).is_err());
        value.version = 3;
        value.ipv6 = None;
        assert!(validate_cleanup_journal(&path, &value).is_err());
    }
    #[test]
    fn ipv6_address_readback_requires_original_interface_and_ready_exact_address() {
        let mut own = journal();
        own.ipv6 = dual_offer().ipv6;
        let mut row = serde_json::json!([{"ifname":"tun7","ifindex":17,"addr_info":[{"family":"inet6","local":"fd12::1","prefixlen":126}]}]);
        assert!(owned_ipv6_address_ready(&serde_json::to_vec(&row).unwrap(), &own).unwrap());
        for flag in ["tentative", "dadfailed"] {
            row[0]["addr_info"][0][flag] = serde_json::json!(true);
            assert!(!owned_ipv6_address_ready(&serde_json::to_vec(&row).unwrap(), &own).unwrap());
            row[0]["addr_info"][0].as_object_mut().unwrap().remove(flag);
        }
        row[0]["ifindex"] = serde_json::json!(99);
        assert!(!owned_ipv6_address_ready(&serde_json::to_vec(&row).unwrap(), &own).unwrap());
        assert!(owned_ipv6_address_ready(b"bad", &own).is_err());
    }
    #[test]
    fn ipv6_firewall_is_owned_exact_dns_scoped_and_masqueraded() {
        let mut offer = dual_offer();
        offer.dns_service = Some(centeral_sdk::vpn::DnsServiceCapability {
            mode: Default::default(),
            resolver_addresses: vec!["fd99::53".parse().unwrap()],
        });
        let rules = firewall_rules(&journal(), &offer);
        for protocol in ["tcp", "udp"] {
            let exact = format!(
                "iif 17 ip6 saddr fd12::2 ip6 daddr fd99::53 ip6 nexthdr {protocol} {protocol} dport 53 accept;"
            );
            assert_eq!(rules.matches(&exact).count(), 2);
        }
        assert!(rules.contains("iif 17 ip6 saddr fd12::2 masquerade;"));
        assert!(rules.contains("oif 17 ip6 daddr fd12::2 ct state established,related accept;"));
        assert!(rules.contains("ip6 daddr != 2000::/3 drop;"));
        assert!(
            rules.find("ip6 nexthdr tcp").unwrap() < rules.find("ip6 daddr != 2000::/3").unwrap()
        );
        offer.ipv6 = None;
        let v4 = firewall_rules(&journal(), &offer);
        assert!(!v4.contains("ip6 "));
        assert!(v4.contains("iif 17 ip saddr 100.90.0.2 masquerade;"));
    }
}

/// Shared schema compatibility for exit recovery and cross-role admission.
pub(crate) fn validate_exit_journal_version(
    version: u8,
    request_nonce: Option<[u8; 16]>,
    ipv6: Option<Ipv6Lease>,
) -> std::result::Result<(), FailureCode> {
    if !matches!(version, 1..=3)
        || (version >= 2 && request_nonce.is_none())
        || (version == 3) != ipv6.is_some()
        || ipv6.is_some_and(|pair| pair.validate().is_err())
        || (version == 1 && request_nonce.is_some())
    {
        return Err(FailureCode::CleanupPending);
    }
    Ok(())
}

fn validate_cleanup_journal(
    path: &Path,
    journal: &ExitCleanupJournal,
) -> std::result::Result<(), FailureCode> {
    validate_exit_journal_version(journal.version, journal.request_nonce, journal.ipv6)?;
    if journal.generation
        != journal
            .lease_id
            .0
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
        || journal.generation.len() != 32
        || !journal.generation.bytes().all(|b| b.is_ascii_hexdigit())
        || journal.table != format!("centeral_vpn_{}", journal.generation)
        || path.file_stem().and_then(|v| v.to_str()) != Some(journal.generation.as_str())
        || (!journal.interface.is_empty() && !valid_interface_name(&journal.interface))
        || journal.interface_index == Some(0)
        || journal.owner_pid == 0
        || journal.owner_start_ticks == 0
        || journal.owner_boot_id.is_empty()
        || journal.owner_boot_id.len() > 64
        || journal.namespace_inode == 0
        || journal.invoking_uid == 0
        || journal.host == journal.client
        || (u32::from(journal.host) & !3) != (u32::from(journal.client) & !3)
        || journal.host_dns_changed
        || journal.global_forwarding_changed
    {
        return Err(FailureCode::CleanupPending);
    }
    Ok(())
}

async fn reconcile_departed_journal(
    user: InvokingUser,
    path: &Path,
    mut journal: ExitCleanupJournal,
    namespace: &std::fs::Metadata,
    boot: &str,
) -> std::result::Result<ExitCleanupJournal, FailureCode> {
    if journal.invoking_uid != user.uid()
        || journal.namespace_device != namespace.dev()
        || journal.namespace_inode != namespace.ino()
    {
        return Err(FailureCode::CleanupPending);
    }
    if boot.trim() == journal.owner_boot_id
        && process_start(journal.owner_pid).map_err(|_| FailureCode::CleanupPending)?
            == Some(journal.owner_start_ticks)
    {
        return Err(FailureCode::PoolUnavailable);
    }
    if journal.firewall_attempted {
        remove_owned_firewall(Path::new(NFT), &journal)
            .await
            .map_err(|_| FailureCode::CleanupPending)?;
    }
    // Death closes the nonpersistent TUN. Independently check its route has
    // gone; never delete an interface/route that could belong to a new owner.
    if !owned_route_absent(&journal).await.unwrap_or(false) {
        return Err(FailureCode::CleanupPending);
    }
    journal.phase = "closed".into();
    replace_journal(path, &journal).map_err(|_| FailureCode::CleanupPending)?;
    Ok(journal)
}

#[path = "platform/host_recovery.rs"]
pub(crate) mod recovery;
