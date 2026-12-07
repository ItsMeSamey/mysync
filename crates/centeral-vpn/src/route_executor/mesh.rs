//! Original root host allocation and exact peer routes. No default, DNS, NAT or transit changes.
//! The helper actor retains this owner until Closed, including after a failed operation wait.
use super::*;
use crate::mesh_helper::spec::{HostBinding, MeshLeaseSpec, PeerBinding};
use crate::mesh_helper::writes::PeerQuiescence;
use crate::protocol::InvokingUser;
use std::net::{IpAddr, Ipv4Addr};

const MESH: &str = "/run/centeral-vpn/mesh-hosts";
const FORMAT: &str = "centeral.mesh.host.v1";
const MAX_OPERATIONS: u64 = 2048;

#[derive(Clone, Debug)]
pub(crate) enum Operation {
    Prepare {
        underlays: Vec<IpAddr>,
    },
    AddPeer {
        spec: Box<MeshLeaseSpec>,
        underlays: Vec<IpAddr>,
    },
    Enable,
    RetirePeer {
        binding: PeerBinding,
        cutoff: u64,
    },
    Close,
}
#[derive(Clone, Debug)]
pub(crate) enum Receipt {
    Prepared(OwnedLinkName),
    PeerInstalled(PeerBinding),
    Enabled,
    PeerClosed(PeerBinding),
    Closed,
}
struct PeerRoute {
    spec: MeshLeaseSpec,
    owned: bool,
    quiesced: Option<u64>,
}
struct State {
    host: HostBinding,
    allocator: Option<File>,
    journal: RootJournal,
    progress: watch::Sender<String>,
    device: Option<Arc<AsyncDevice>>,
    original: Option<OwnedLinkName>,
    peers: BTreeMap<u64, PeerRoute>,
    last_peer_sequence: u64,
    sequence: u64,
    command_inflight: bool,
    prepared: bool,
    enabled: bool,
    closing: bool,
    closed: bool,
    initialized: Result<(), String>,
}

/// Store in the helper's retained owner BEFORE awaiting any method. A dropped wait borrows
/// the same JoinHandle; it cannot detach a command or release the original TUN/allocator.
#[must_use]
pub(crate) struct MeshRouteLease {
    state: Arc<Mutex<State>>,
    operation: Option<JoinHandle<Result<Receipt, String>>>,
    result: Option<Result<Receipt, String>>,
    join_failed: bool,
}
impl MeshRouteLease {
    /// Called only from Invocation's verified ordinary-consent entry. No asynchronous work.
    /// Once a directory exists, initialization failure is carried by this retained owner.
    pub(crate) fn reserve(
        host: HostBinding,
        user: InvokingUser,
        provider_pid: u32,
    ) -> Result<Self, String> {
        if user.uid() == 0
            || provider_pid == 0
            || rustix::process::getuid().as_raw() != 0
            || rustix::process::geteuid().as_raw() != 0
        {
            return Err("mesh requires the original normally authorized helper invocation".into());
        }
        let (allocator, _) = open_common_allocator()?;
        ensure_no_pending_client_allocations()?;
        ensure_no_unclosed_exit_record()?;
        let parent = mesh_directory()?;
        let path = Path::new(MESH).join(hex_bytes(&host.fields().lease));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|e| e.to_string())?;
        let mut journal = RootJournal::new(path, parent);
        let initialized = journal.open().and_then(|()| {
            journal.record(
                "reserved.json",
                &json!({
                    "format": FORMAT, "host": host.fields(), "invoking_uid": user.uid(),
                    "provider_pid": provider_pid, "owner_pid": std::process::id()
                }),
            )
        });
        let (progress, _) = watch::channel("mesh reserved".into());
        Ok(Self {
            state: Arc::new(Mutex::new(State {
                host,
                allocator: Some(allocator),
                journal,
                progress,
                device: None,
                original: None,
                peers: BTreeMap::new(),
                last_peer_sequence: 0,
                sequence: 0,
                command_inflight: false,
                prepared: false,
                enabled: false,
                closing: false,
                closed: false,
                initialized,
            })),
            operation: None,
            result: None,
            join_failed: false,
        })
    }
    pub(crate) fn start(&mut self, operation: Operation) -> Result<(), String> {
        if self.operation.is_some() || self.join_failed {
            return Err("original mesh operation must be joined; failed join remains debt".into());
        }
        self.result = None;
        let state = self.state.clone();
        self.operation = Some(tokio::spawn(async move {
            let mut state = state.lock().await;
            state.execute(operation).await
        }));
        Ok(())
    }
    pub(crate) async fn wait(&mut self) -> Result<Receipt, String> {
        if let Some(result) = &self.result {
            return result.clone();
        }
        let task = self
            .operation
            .as_mut()
            .ok_or("no original mesh operation")?;
        let result = match task.await {
            Ok(result) => result,
            Err(error) => {
                self.join_failed = true;
                Err(format!("mesh operation join failed: {error}"))
            }
        };
        self.operation.take();
        self.result = Some(result.clone());
        result
    }
    /// Actual packet tasks retain this Arc. Close refuses to drop the original TUN until all
    /// borrowers are released after their task joins, independently of write ACK delivery.
    pub(crate) async fn packet_device(&self) -> Result<Arc<AsyncDevice>, String> {
        let state = self.state.lock().await;
        if !state.prepared || state.closing || state.closed {
            return Err("mesh host is not prepared".into());
        }
        state.exact_device()?;
        state
            .device
            .clone()
            .ok_or("original mesh TUN missing".into())
    }
    pub(crate) async fn record_dns(
        &self,
        event: &str,
        data: serde_json::Value,
    ) -> Result<(), String> {
        let mut state = self.state.lock().await;
        state.exact_device()?;
        state.record(event, &data)
    }
    pub(crate) async fn peer_bindings(&self) -> Vec<PeerBinding> {
        self.state
            .lock()
            .await
            .peers
            .values()
            .map(|peer| peer.spec.binding())
            .collect()
    }
    pub(crate) async fn record_quiescence(&self, receipt: PeerQuiescence) -> Result<(), String> {
        let mut state = self.state.lock().await;
        let peer = state
            .peers
            .get_mut(&receipt.binding().sequence)
            .ok_or("unknown original mesh peer")?;
        if peer.spec.binding() != receipt.binding() {
            return Err("mesh quiescence binding changed".into());
        }
        if peer
            .quiesced
            .is_some_and(|cutoff| cutoff != receipt.cutoff())
        {
            return Err("mesh quiescence cutoff changed".into());
        }
        peer.quiesced = Some(receipt.cutoff());
        Ok(())
    }
}
impl State {
    fn exact_device(&self) -> Result<(), String> {
        let device = self.device.as_ref().ok_or("original mesh TUN missing")?;
        let link = self
            .original
            .as_ref()
            .ok_or("original mesh link identity unresolved")?;
        if device.if_index().map_err(|e| e.to_string())? != link.index
            || device.name().map_err(|e| e.to_string())? != link.name
        {
            return Err("original mesh TUN identity changed".into());
        }
        Ok(())
    }
    fn record(&mut self, suffix: &str, value: &Value) -> Result<(), String> {
        self.journal
            .record(&format!("{:04}-{suffix}.json", self.sequence), value)
    }
    async fn command(&mut self, argv: Vec<String>) -> Result<ChildReceipt, String> {
        self.record("command-intent", &json!({"arguments": argv}))?;
        self.command_inflight = true;
        let receipt = run_ip(&argv, &self.progress).await;
        self.command_inflight = false;
        // Callers set mutation ownership before any fallible journal publication.
        Ok(receipt)
    }
    async fn execute(&mut self, operation: Operation) -> Result<Receipt, String> {
        if self.command_inflight {
            return Err("original mesh command outcome remains unknown".into());
        }
        if self.closed {
            return match operation {
                Operation::Close => Ok(Receipt::Closed),
                _ => Err("mesh host closed".into()),
            };
        }
        if self.sequence >= MAX_OPERATIONS
            && !matches!(operation, Operation::Close | Operation::RetirePeer { .. })
        {
            return Err("mesh host journal bound reached; retire this original host".into());
        }
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or("mesh operation sequence exhausted")?;
        if !matches!(operation, Operation::Close) {
            self.initialized.clone()?;
        }
        self.record("operation", &json!({"operation": format!("{operation:?}")}))?;
        match operation {
            Operation::Prepare { underlays } => self.prepare(underlays).await,
            Operation::AddPeer { spec, underlays } => self.add_peer(*spec, underlays).await,
            Operation::Enable => self.enable(),
            Operation::RetirePeer { binding, cutoff } => self.retire_peer(binding, cutoff).await,
            Operation::Close => self.close().await,
        }
    }
    async fn prepare(&mut self, underlays: Vec<IpAddr>) -> Result<Receipt, String> {
        validate_underlays(&underlays, std::iter::once(self.host.fields().local))?;
        if self.closing {
            return Err("mesh host closing".into());
        }
        if self.prepared {
            self.exact_device()?;
            return Ok(Receipt::Prepared(self.original.clone().unwrap()));
        }
        if self.device.is_some() {
            return Err("partial original mesh creation needs cleanup".into());
        }
        let observed = observe_policy(&self.progress).await?;
        ensure_ordinary_underlay_rules(&observed)?;
        ensure_available(self.host.fields().local, &observed.routes4, &self.progress).await?;
        self.record("create-intent", &json!({"host": self.host.fields()}))?;
        let device = DeviceBuilder::new()
            .mtu(self.host.fields().mtu)
            .packet_information(false)
            .enable(false)
            .build_async()
            .map_err(|e| e.to_string())?;
        self.device = Some(Arc::new(device));
        let device = self.device.as_ref().unwrap();
        let link = OwnedLinkName {
            index: device.if_index().map_err(|e| e.to_string())?,
            name: device.name().map_err(|e| e.to_string())?,
        };
        if !link.valid() {
            return Err("invalid newly owned mesh TUN identity".into());
        }
        self.original = Some(link.clone());
        self.record(
            "created",
            &json!({"ifindex": link.index, "ifname": link.name}),
        )?;
        self.exact_device()?;
        let receipt = self
            .command(vec![
                "-4".into(),
                "address".into(),
                "add".into(),
                format!("{}/32", self.host.fields().local),
                "dev".into(),
                link.name.clone(),
                "noprefixroute".into(),
            ])
            .await?;
        self.record(
            "address-result",
            &serde_json::to_value(&receipt).map_err(|e| e.to_string())?,
        )?;
        if !receipt.successful() {
            return Err("mesh address addition did not succeed; original TUN retained".into());
        }
        verify_address(&link, &self.host, &self.progress).await?;
        self.prepared = true;
        Ok(Receipt::Prepared(link))
    }
    async fn add_peer(
        &mut self,
        spec: MeshLeaseSpec,
        underlays: Vec<IpAddr>,
    ) -> Result<Receipt, String> {
        if !self.prepared
            || self.closing
            || !self.host.accepts(&spec)
            || spec.fields().mtu != self.host.fields().mtu
        {
            return Err(
                "mesh peer requires the original prepared host and exact native MTU".into(),
            );
        }
        self.exact_device()?;
        validate_underlays(
            &underlays,
            std::iter::once(self.host.fields().local)
                .chain(std::iter::once(spec.fields().peer))
                .chain(self.peers.values().map(|peer| peer.spec.fields().peer)),
        )?;
        let binding = spec.binding();
        if let Some(peer) = self.peers.get(&binding.sequence) {
            if peer.spec == spec && peer.owned && peer.quiesced.is_none() {
                require_exact_peer(&spec, self.original.as_ref().unwrap(), &self.progress).await?;
                return Ok(Receipt::PeerInstalled(binding));
            }
            return Err("original mesh peer operation is changed or incomplete".into());
        }
        if binding.sequence <= self.last_peer_sequence
            || self.peers.len() >= 32
            || self.peers.values().any(|peer| {
                peer.spec.fields().peer == spec.fields().peer
                    || peer.spec.fields().peer_device == spec.fields().peer_device
            })
        {
            return Err("stale mesh peer grant or duplicate/bounded peer ownership".into());
        }
        let observed = observe_policy(&self.progress).await?;
        ensure_ordinary_underlay_rules(&observed)?;
        ensure_available(spec.fields().peer, &observed.routes4, &self.progress).await?;
        let link = self.original.clone().unwrap();
        verify_address(&link, &self.host, &self.progress).await?;
        self.last_peer_sequence = binding.sequence;
        self.peers.insert(
            binding.sequence,
            PeerRoute {
                spec: spec.clone(),
                owned: false,
                quiesced: None,
            },
        );
        self.record(
            "peer-intent",
            &json!({"peer": spec.fields(), "underlays": underlays}),
        )?;
        let receipt = self.command(peer_arguments("add", &spec, &link)).await?;
        self.peers.get_mut(&binding.sequence).unwrap().owned = receipt.successful();
        self.record(
            "peer-result",
            &serde_json::to_value(&receipt).map_err(|e| e.to_string())?,
        )?;
        if !receipt.successful() {
            return Err("mesh peer add failed/unknown; no existing route adopted".into());
        }
        self.exact_device()?;
        require_exact_peer(&spec, &link, &self.progress).await?;
        Ok(Receipt::PeerInstalled(binding))
    }
    fn enable(&mut self) -> Result<Receipt, String> {
        if !self.prepared
            || self.closing
            || !self.peers.values().any(|p| p.owned && p.quiesced.is_none())
        {
            return Err("mesh activation requires an installed live peer".into());
        }
        self.exact_device()?;
        self.record("enable-intent", &json!({"enabled": true}))?;
        let result = self
            .device
            .as_ref()
            .unwrap()
            .enabled(true)
            .map_err(|e| e.to_string());
        self.record("enable-result", &json!({"result": result}))?;
        result?;
        let link = self.original.as_ref().ok_or("original mesh link missing")?;
        let flags = std::fs::read_to_string(format!("/sys/class/net/{}/flags", link.name))
            .map_err(|e| e.to_string())?;
        if u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16)
            .map_err(|e| e.to_string())?
            & 1
            == 0
        {
            return Err("original mesh TUN did not reach IFF_UP".into());
        }
        self.exact_device()?;
        self.enabled = true;
        Ok(Receipt::Enabled)
    }
    async fn retire_peer(&mut self, binding: PeerBinding, cutoff: u64) -> Result<Receipt, String> {
        self.exact_device()?;
        let peer = self
            .peers
            .get(&binding.sequence)
            .ok_or("unknown original mesh peer")?;
        if peer.spec.binding() != binding || peer.quiesced != Some(cutoff) {
            return Err("original peer writer has not confirmed the exact stopped cutoff".into());
        }
        let spec = peer.spec.clone();
        let link = self.original.clone().unwrap();
        let rows = peer_rows(&spec, &self.progress).await?;
        if !rows.is_empty() {
            if !peer.owned || rows.len() != 1 || !exact_peer(&rows[0], &spec, &link) {
                return Err(
                    "mesh peer route changed or add outcome unknown; do not delete another owner"
                        .into(),
                );
            }
            let receipt = self.command(peer_arguments("del", &spec, &link)).await?;
            self.record(
                "peer-remove-result",
                &serde_json::to_value(&receipt).map_err(|e| e.to_string())?,
            )?;
            if !receipt.successful() {
                return Err("original mesh peer route deletion failed".into());
            }
        }
        if !peer_rows(&spec, &self.progress).await?.is_empty() {
            return Err("mesh peer route is still present".into());
        }
        self.record(
            "peer-closed",
            &json!({"binding": spec.fields(), "cutoff": cutoff}),
        )?;
        self.peers.remove(&binding.sequence);
        Ok(Receipt::PeerClosed(binding))
    }
    async fn close(&mut self) -> Result<Receipt, String> {
        self.closing = true;
        if let Some(device) = &self.device {
            if Arc::strong_count(device) != 1 {
                return Err("original mesh packet workers still retain the TUN".into());
            }
            if self.original.is_none() {
                self.original = Some(OwnedLinkName {
                    index: device.if_index().map_err(|e| e.to_string())?,
                    name: device.name().map_err(|e| e.to_string())?,
                });
            }
            self.exact_device()?;
            self.record("disable-intent", &json!({"enabled": false}))?;
            let result = self
                .device
                .as_ref()
                .unwrap()
                .enabled(false)
                .map_err(|e| e.to_string());
            self.record("disable-result", &json!({"result": result}))?;
            result?;
            self.enabled = false;
            if !self.peers.is_empty() {
                return Err(
                    "original mesh TUN disabled; peer route cleanup remains pending".into(),
                );
            }
            self.record(
                "tun-close-intent",
                &json!({"ifindex": self.original.as_ref().map(|link| link.index)}),
            )?;
            self.device.take();
        }
        if !self.peers.is_empty() {
            return Err("original mesh peer route ownership remains unresolved".into());
        }
        if let Some(link) = &self.original {
            confirm_original_link_and_local_routes_gone(
                link,
                self.host.fields().local,
                &self.progress,
            )
            .await?;
        }
        self.journal.record(
            "closed.json",
            &json!({"format": FORMAT, "host": self.host.fields(), "network_closed": true}),
        )?;
        self.closed = true;
        self.allocator.take();
        Ok(Receipt::Closed)
    }
}

fn peer_arguments(action: &str, spec: &MeshLeaseSpec, link: &OwnedLinkName) -> Vec<String> {
    vec![
        "-4".into(),
        "route".into(),
        action.into(),
        format!("{}/32", spec.fields().peer),
        "table".into(),
        "main".into(),
        "dev".into(),
        link.name.clone(),
        "src".into(),
        spec.fields().local.to_string(),
        "scope".into(),
        "link".into(),
        "proto".into(),
        "192".into(),
    ]
}
fn exact_peer(row: &Value, spec: &MeshLeaseSpec, link: &OwnedLinkName) -> bool {
    let Some(object) = row.as_object() else {
        return false;
    };
    object.keys().all(|key| {
        matches!(
            key.as_str(),
            "dst" | "table" | "dev" | "prefsrc" | "scope" | "protocol" | "flags" | "type"
        )
    }) && row.get("dst").and_then(Value::as_str).is_some_and(|value| {
        value == spec.fields().peer.to_string() || value == format!("{}/32", spec.fields().peer)
    }) && row
        .get("table")
        .is_none_or(|value| integer(Some(value)) == Some(254))
        && row.get("dev").and_then(Value::as_str) == Some(link.name.as_str())
        && row.get("prefsrc").and_then(Value::as_str)
            == Some(spec.fields().local.to_string().as_str())
        && integer(row.get("protocol")) == Some(192)
        && row
            .get("scope")
            .is_some_and(|v| v.as_str() == Some("link") || integer(Some(v)) == Some(253))
        && row
            .get("type")
            .is_none_or(|v| v.as_str() == Some("unicast"))
        && row.get("flags").is_none_or(|v| {
            v.as_array().is_some_and(|flags| {
                flags.is_empty() || flags.iter().all(|flag| flag.as_str() == Some("linkdown"))
            })
        })
}
async fn peer_rows(
    spec: &MeshLeaseSpec,
    progress: &watch::Sender<String>,
) -> Result<Vec<Value>, String> {
    read_json(
        &[
            "-j".into(),
            "-N".into(),
            "-4".into(),
            "route".into(),
            "show".into(),
            "table".into(),
            "all".into(),
            "exact".into(),
            format!("{}/32", spec.fields().peer),
        ],
        progress,
    )
    .await
}
async fn require_exact_peer(
    spec: &MeshLeaseSpec,
    link: &OwnedLinkName,
    progress: &watch::Sender<String>,
) -> Result<(), String> {
    let rows = peer_rows(spec, progress).await?;
    if rows.len() != 1 || !exact_peer(&rows[0], spec, link) {
        return Err("original exact mesh peer route is not observed".into());
    }
    Ok(())
}
async fn verify_address(
    link: &OwnedLinkName,
    host: &HostBinding,
    progress: &watch::Sender<String>,
) -> Result<(), String> {
    let rows = read_json(
        &[
            "-j".into(),
            "-4".into(),
            "address".into(),
            "show".into(),
            "dev".into(),
            link.name.clone(),
        ],
        progress,
    )
    .await?;
    if rows.len() != 1
        || integer(rows[0].get("ifindex")) != Some(link.index)
        || rows[0].get("ifname").and_then(Value::as_str) != Some(link.name.as_str())
        || integer(rows[0].get("mtu")) != Some(u32::from(host.fields().mtu))
    {
        return Err("original mesh address interface/MTU changed".into());
    }
    let infos = rows[0]
        .get("addr_info")
        .and_then(Value::as_array)
        .ok_or("missing mesh address observations")?;
    if infos.len() != 1
        || infos[0].get("local").and_then(Value::as_str)
            != Some(host.fields().local.to_string().as_str())
        || integer(infos[0].get("prefixlen")) != Some(32)
        || infos[0].get("noprefixroute").and_then(Value::as_bool) != Some(true)
    {
        return Err("original mesh address is not the exact owned /32 noprefixroute".into());
    }
    Ok(())
}
async fn ensure_available(
    address: Ipv4Addr,
    routes: &[Value],
    progress: &watch::Sender<String>,
) -> Result<(), String> {
    let rows = read_json(
        &["-j".into(), "-4".into(), "address".into(), "show".into()],
        progress,
    )
    .await?;
    for row in rows {
        let infos = row
            .get("addr_info")
            .and_then(Value::as_array)
            .ok_or("missing address information")?;
        if infos.iter().any(|info| {
            info.get("local").and_then(Value::as_str) == Some(address.to_string().as_str())
        }) {
            return Err("mesh address is already owned by another interface".into());
        }
    }
    for row in routes {
        let dst = row
            .get("dst")
            .and_then(Value::as_str)
            .ok_or("unrecognized IPv4 route destination")?;
        if dst == "default" {
            continue;
        }
        let (network, bits) = match dst.split_once('/') {
            Some((ip, bits)) => (ip, bits.parse::<u8>().map_err(|e| e.to_string())?),
            None => (dst, 32),
        };
        let network = network.parse::<Ipv4Addr>().map_err(|e| e.to_string())?;
        if bits > 32 {
            return Err("invalid observed route prefix".into());
        }
        let mask = if bits == 0 {
            0
        } else {
            u32::MAX << (32 - bits)
        };
        if bits != 0 && u32::from(address) & mask == u32::from(network) & mask {
            return Err("mesh address overlaps another existing explicit route".into());
        }
    }
    Ok(())
}
fn mesh_directory() -> Result<File, String> {
    match std::fs::DirBuilder::new().mode(0o700).create(MESH) {
        Ok(()) => File::open(ROOT)
            .and_then(|file| file.sync_all())
            .map_err(|e| e.to_string())?,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.to_string()),
    }
    trusted(Path::new(MESH), true, Some(0o700))?;
    fs::open(
        MESH,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|e| e.to_string())
}
/// Called under the existing common allocator by client, exit and mesh reservations.
/// Absence is compatible with old installations; incomplete/unknown state is never adopted.
pub(super) fn ensure_no_pending_mesh_hosts() -> Result<(), String> {
    match std::fs::symlink_metadata(MESH) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.to_string()),
        Ok(_) => trusted(Path::new(MESH), true, Some(0o700))?,
    }
    for (count, entry) in std::fs::read_dir(MESH)
        .map_err(|e| e.to_string())?
        .enumerate()
    {
        if count >= MAX_ALLOCATIONS {
            return Err("mesh journal inventory exceeds its bound".into());
        }
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "unrecognized mesh journal name")?;
        if !hex_id(&name, 32) {
            return Err("unrecognized mesh journal entry".into());
        }
        trusted(&entry.path(), true, Some(0o700))?;
        let closed = read_root_record(&entry.path().join("closed.json"))?;
        let host: crate::mesh_helper::spec::HostFields = serde_json::from_value(
            closed
                .get("host")
                .cloned()
                .ok_or("missing mesh host binding")?,
        )
        .map_err(|e| e.to_string())?;
        let host = HostBinding::new(host)?;
        if closed.get("format").and_then(Value::as_str) != Some(FORMAT)
            || closed.get("network_closed").and_then(Value::as_bool) != Some(true)
            || hex_bytes(&host.fields().lease) != name
        {
            return Err("original mesh host cleanup remains unresolved".into());
        }
    }
    Ok(())
}

fn validate_underlays(
    underlays: &[IpAddr],
    owned_addresses: impl Iterator<Item = Ipv4Addr>,
) -> Result<(), String> {
    if underlays.is_empty()
        || underlays.len() > 128
        || underlays
            .iter()
            .any(|address| address.is_unspecified() || address.is_multicast())
        || owned_addresses
            .into_iter()
            .any(|address| underlays.contains(&IpAddr::V4(address)))
    {
        return Err(
            "known current underlays are missing, invalid or overlap a mesh host route".into(),
        );
    }
    Ok(())
}

#[cfg(test)]
#[path = "mesh_tests.rs"]
mod tests;
