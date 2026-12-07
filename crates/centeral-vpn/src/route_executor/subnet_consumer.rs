//! Retained original subnet TUN/route owner for consumer and router roles.
//! Router adds one owned scoped firewall; neither role changes DNS or global forwarding.
#[path = "subnet_router.rs"]
mod router;
use super::*;
use crate::protocol::InvokingUser;
use crate::subnet_helper::helper_main::ConsumerIoQuiescence;
use crate::subnet_helper::spec::{Role, Spec};
use centeral_sdk::subnet::Ipv4Prefix;
use std::net::{IpAddr, Ipv4Addr};

const CONSUMERS: &str = "/run/centeral-vpn/subnet-consumers";
const FORMAT: &str = "centeral.mesh.subnet.consumer.v1";
const MAX_OPERATIONS: u64 = 2048;

#[derive(Clone, Debug)]
pub(crate) enum Operation {
    Prepare { underlays: Vec<IpAddr> },
    Enable { underlays: Vec<IpAddr> },
    Close,
    InspectRouter,
}
#[derive(Clone, Debug)]
pub(crate) enum Receipt {
    Prepared(OwnedLinkName),
    Enabled,
    Closed,
    RouterStatus(crate::subnet_helper::protocol::RouterStatus),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RouteOwnership {
    NotAttempted,
    Unknown,
    Owned,
    Removed,
}
struct State {
    spec: Spec,
    allocator: Option<File>,
    journal: RootJournal,
    progress: watch::Sender<String>,
    device: Option<Arc<AsyncDevice>>,
    original: Option<OwnedLinkName>,
    route: RouteOwnership,
    router: Option<router::FirewallOwner>,
    exposed: bool,
    quiesced: bool,
    prepared: bool,
    enabled: bool,
    closing: bool,
    closed: bool,
    sequence: u64,
    command_sequence: u64,
    command_inflight: bool,
    initialized: Result<(), String>,
}

/// The dispatcher retains this owner before starting work and through explicit Closed.
/// A cancelled wait never detaches the original operation or releases its TUN/allocator.
#[must_use]
pub(crate) struct ConsumerRouteLease {
    state: Arc<Mutex<State>>,
    operation: Option<JoinHandle<Result<Receipt, String>>>,
    result: Option<Result<Receipt, String>>,
    join_failed: bool,
}
impl ConsumerRouteLease {
    #[cfg(test)]
    pub(crate) fn closed_without_resources_for_test(spec: Spec) -> Self {
        let mut state = tests::inert_state();
        state.spec = spec;
        state.closed = true;
        Self {
            state: Arc::new(Mutex::new(state)),
            operation: None,
            result: None,
            join_failed: false,
        }
    }
    /// Only the existing verified ordinary-consent invocation calls this constructor.
    pub(crate) fn reserve(
        spec: Spec,
        user: InvokingUser,
        provider_pid: u32,
    ) -> Result<Self, String> {
        if user.uid() == 0
            || provider_pid == 0
            || rustix::process::getuid().as_raw() != 0
            || rustix::process::geteuid().as_raw() != 0
        {
            return Err(
                "Subnet consumer requires the original authorized helper invocation".into(),
            );
        }
        let (allocator, _) = open_common_allocator()?;
        ensure_no_pending_client_allocations()?;
        ensure_no_unclosed_exit_record()?;
        ensure_no_unclosed_subnet_record()?;
        let parent = consumer_directory()?;
        let path = Path::new(CONSUMERS).join(hex_bytes(&spec.fields().allocation));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(|e| e.to_string())?;
        let mut journal = RootJournal::new(path, parent);
        let initialized = journal.open().and_then(|()| {
            journal.record(
                "reserved.json",
                &json!({
                    "format": FORMAT, "spec": spec.fields(), "invoking_uid": user.uid(),
                    "provider_pid": provider_pid, "owner_pid": std::process::id()
                }),
            )
        });
        let (progress, _) = watch::channel("subnet consumer reserved".into());
        Ok(Self {
            state: Arc::new(Mutex::new(State {
                spec,
                allocator: Some(allocator),
                journal,
                progress,
                device: None,
                original: None,
                route: RouteOwnership::NotAttempted,
                router: None,
                exposed: false,
                quiesced: false,
                prepared: false,
                enabled: false,
                closing: false,
                closed: false,
                sequence: 0,
                command_sequence: 0,
                command_inflight: false,
                initialized,
            })),
            operation: None,
            result: None,
            join_failed: false,
        })
    }
    pub(crate) fn start(&mut self, operation: Operation) -> Result<(), String> {
        if self.operation.is_some() || self.join_failed {
            return Err(
                "Original subnet operation must be joined; failed join remains debt".into(),
            );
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
            .ok_or("No original subnet operation")?;
        let result = match task.await {
            Ok(result) => result,
            Err(error) => {
                self.join_failed = true;
                Err(format!("Subnet operation join failed: {error}"))
            }
        };
        self.operation.take();
        self.result = Some(result.clone());
        result
    }
    /// Once exposed, even a failed packet-task start needs the dispatcher's joined-task token.
    pub(crate) async fn packet_device(&self) -> Result<Arc<AsyncDevice>, String> {
        let mut state = self.state.lock().await;
        if !state.prepared || state.exposed || state.closing || state.closed || state.quiesced {
            return Err("Original consumer TUN is not available for packet tasks".into());
        }
        state.exact_device()?;
        state.exposed = true;
        state
            .device
            .clone()
            .ok_or("Original consumer TUN missing".into())
    }
    /// The dispatcher retains the non-cloneable proof through cleanup. Cancelling this
    /// borrowed wait or a failed readback cannot destroy the original joined-task evidence.
    pub(crate) async fn record_quiescence(
        &self,
        proof: &ConsumerIoQuiescence,
    ) -> Result<(), String> {
        let mut state = self.state.lock().await;
        if proof.allocation() != state.spec.fields().allocation
            || state.original.as_ref() != Some(proof.link())
        {
            return Err("Subnet task quiescence belongs to another allocation or link".into());
        }
        if state.closed && state.quiesced {
            return Ok(());
        }
        state.exact_device()?;
        if state
            .device
            .as_ref()
            .is_none_or(|device| Arc::strong_count(device) != 1)
        {
            return Err("Original consumer packet tasks still retain the TUN".into());
        }
        state.quiesced = true;
        state.closing = true;
        Ok(())
    }
}
impl State {
    fn exact_device(&self) -> Result<(), String> {
        let device = self
            .device
            .as_ref()
            .ok_or("Original consumer TUN missing")?;
        let link = self
            .original
            .as_ref()
            .ok_or("Original consumer link unresolved")?;
        if device.if_index().map_err(|e| e.to_string())? != link.index
            || device.name().map_err(|e| e.to_string())? != link.name
        {
            return Err("Original consumer TUN identity changed".into());
        }
        Ok(())
    }
    fn record(&mut self, suffix: &str, value: &Value) -> Result<(), String> {
        self.journal
            .record(&format!("{:04}-{suffix}.json", self.sequence), value)
    }
    async fn command(&mut self, argv: Vec<String>) -> Result<ChildReceipt, String> {
        self.command_sequence = self
            .command_sequence
            .checked_add(1)
            .ok_or("Consumer command sequence exhausted")?;
        self.record(
            &format!("command-{:04}-intent", self.command_sequence),
            &json!({"arguments": argv}),
        )?;
        // Policy/readback awaits may have observed a rename. Never mutate a captured
        // interface name unless it still belongs to this retained original descriptor.
        self.exact_device()?;
        self.command_inflight = true;
        let receipt = run_ip(&argv, &self.progress).await;
        self.command_inflight = false;
        Ok(receipt)
    }
    async fn execute(&mut self, operation: Operation) -> Result<Receipt, String> {
        if self.command_inflight {
            return Err("Original subnet command outcome remains unknown".into());
        }
        if self.closed {
            return match operation {
                Operation::Close => Ok(Receipt::Closed),
                _ => Err("Subnet consumer is closed".into()),
            };
        }
        // Read-only periodic observation is retained by the same task owner,
        // but must not consume the bounded mutation journal or operation slots.
        if matches!(operation, Operation::InspectRouter) {
            if !self.enabled || self.closing || self.spec.fields().role != Role::Router {
                return Err("Router status unavailable outside the enabled original owner".into());
            }
            // A capacity notice cannot substitute for continued ownership of the
            // enabled route, egress and firewall. Scope failures enter the same
            // retained cleanup path as an unsuccessful root operation.
            self.verify_ready(&self.spec.fields().underlays).await?;
            require_flags(
                self.original
                    .as_ref()
                    .ok_or("Original consumer link missing")?,
                true,
            )?;
            let status = match router::capacity(self).await {
                Ok(recorded) => crate::subnet_helper::protocol::RouterStatus::Observed { recorded },
                Err(_) => crate::subnet_helper::protocol::RouterStatus::ObservationUnavailable,
            };
            return Ok(Receipt::RouterStatus(status));
        }
        if self.sequence >= MAX_OPERATIONS && !matches!(operation, Operation::Close) {
            return Err(
                "Consumer journal operation bound reached; close original allocation".into(),
            );
        }
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or("Consumer operation sequence exhausted")?;
        if !matches!(operation, Operation::Close) {
            self.initialized.clone()?;
        }
        self.record("operation", &json!({"operation": format!("{operation:?}")}))?;
        match operation {
            Operation::Prepare { underlays } => self.prepare(underlays).await,
            Operation::Enable { underlays } => self.enable(underlays).await,
            Operation::Close => self.close().await,
            Operation::InspectRouter => unreachable!("handled before mutation accounting"),
        }
    }
    async fn prepare(&mut self, underlays: Vec<IpAddr>) -> Result<Receipt, String> {
        check_current(&self.spec, &underlays)?;
        if self.closing || self.quiesced {
            return Err("Original consumer is retiring".into());
        }
        if self.prepared {
            self.verify_ready(&underlays).await?;
            return Ok(Receipt::Prepared(
                self.original.clone().ok_or("Original link missing")?,
            ));
        }
        if self.device.is_some() {
            return Err("Partial consumer preparation needs original cleanup".into());
        }
        let observed = observe_policy(&self.progress).await?;
        ensure_ordinary_underlay_rules(&observed)?;
        let addresses = address_rows(&self.progress).await?;
        if self.spec.fields().role == Role::Consumer {
            conflicts(&self.spec, None, false, &observed.routes4, &addresses)?;
        }
        self.record(
            "create-intent",
            &json!({"allocation": self.spec.fields().allocation}),
        )?;
        let device = DeviceBuilder::new()
            .mtu(self.spec.fields().mtu)
            .packet_information(false)
            .enable(false)
            .build_async()
            .map_err(|e| e.to_string())?;
        self.device = Some(Arc::new(device));
        let device = self.device.as_ref().ok_or("Original TUN missing")?;
        let link = OwnedLinkName {
            index: device.if_index().map_err(|e| e.to_string())?,
            name: device.name().map_err(|e| e.to_string())?,
        };
        if !link.valid() {
            return Err("Invalid original consumer TUN identity".into());
        }
        self.original = Some(link.clone());
        self.record(
            "created",
            &json!({"ifindex": link.index, "ifname": link.name}),
        )?;
        self.exact_device()?;
        require_flags(&link, false)?;
        if self.spec.fields().role == Role::Router {
            let firewall =
                router::observe(&self.spec, &link, false, &observed.routes4, &addresses)?;
            self.router = Some(router::FirewallOwner::new(firewall));
            self.router
                .as_ref()
                .ok_or("Router firewall owner missing")?
                .verify_before_prepare(&self.progress)
                .await?;
        }
        let address = self
            .command(vec![
                "-4".into(),
                "address".into(),
                "add".into(),
                format!("{}/32", self.spec.fields().local_address),
                "dev".into(),
                link.name.clone(),
                "noprefixroute".into(),
            ])
            .await?;
        self.record(
            "address-result",
            &serde_json::to_value(&address).map_err(|e| e.to_string())?,
        )?;
        if !address.successful() {
            return Err("Consumer address add failed; original TUN retained".into());
        }
        verify_address(&self.spec, &link, &self.progress).await?;
        // Re-observe after creation, immediately before exclusive add. No replace/adoption.
        let observed = observe_policy(&self.progress).await?;
        ensure_ordinary_underlay_rules(&observed)?;
        let addresses = address_rows(&self.progress).await?;
        self.verify_scope(&link, false, &observed.routes4, &addresses)?;
        check_current(&self.spec, &underlays)?;
        self.route = RouteOwnership::Unknown;
        let added = self
            .command(route_arguments("add", &self.spec, &link))
            .await?;
        if added.successful() {
            self.route = RouteOwnership::Owned;
        }
        self.record(
            "route-result",
            &serde_json::to_value(&added).map_err(|e| e.to_string())?,
        )?;
        if self.route != RouteOwnership::Owned {
            return Err(
                "Consumer route add failed or unknown; observed routes are not adopted".into(),
            );
        }
        require_exact_route(&self.spec, &link, &self.progress).await?;
        self.exact_device()?;
        require_flags(&link, false)?;
        if self.router.is_some() {
            router::install(self).await?;
        }
        self.prepared = true;
        Ok(Receipt::Prepared(link))
    }
    async fn verify_ready(&self, underlays: &[IpAddr]) -> Result<(), String> {
        check_current(&self.spec, underlays)?;
        self.exact_device()?;
        let link = self
            .original
            .as_ref()
            .ok_or("Original consumer link missing")?;
        verify_address(&self.spec, link, &self.progress).await?;
        if self.route != RouteOwnership::Owned {
            return Err("Original consumer route is not owned".into());
        }
        require_exact_route(&self.spec, link, &self.progress).await?;
        let observed = observe_policy(&self.progress).await?;
        ensure_ordinary_underlay_rules(&observed)?;
        let addresses = address_rows(&self.progress).await?;
        self.verify_scope(link, true, &observed.routes4, &addresses)?;
        if let Some(router) = &self.router {
            router.verify(&self.progress).await?;
        }
        Ok(())
    }
    fn verify_scope(
        &self,
        link: &OwnedLinkName,
        own_route: bool,
        routes: &[Value],
        addresses: &[Value],
    ) -> Result<(), String> {
        if self.spec.fields().role == Role::Consumer {
            conflicts(&self.spec, Some(link), own_route, routes, addresses)
        } else {
            let current = router::observe(&self.spec, link, own_route, routes, addresses)?;
            if self
                .router
                .as_ref()
                .is_none_or(|owner| owner.firewall != current)
            {
                return Err("Original router egress or local address scope changed".into());
            }
            Ok(())
        }
    }
    async fn enable(&mut self, underlays: Vec<IpAddr>) -> Result<Receipt, String> {
        if !self.prepared || !self.exposed || self.closing || self.quiesced {
            return Err(
                "Consumer enable requires original packet-device handoff and prepared route".into(),
            );
        }
        self.verify_ready(&underlays).await?;
        let link = self
            .original
            .clone()
            .ok_or("Original consumer link missing")?;
        if self.enabled {
            require_flags(&link, true)?;
            check_current(&self.spec, &underlays)?;
            return Ok(Receipt::Enabled);
        }
        require_flags(&link, false)?;
        self.record("enable-intent", &json!({"enabled": true}))?;
        check_current(&self.spec, &underlays)?;
        let result = self
            .device
            .as_ref()
            .ok_or("Original TUN missing")?
            .enabled(true)
            .map_err(|e| e.to_string());
        self.record("enable-result", &json!({"result": result}))?;
        result?;
        self.exact_device()?;
        require_flags(&link, true)?;
        self.enabled = true;
        Ok(Receipt::Enabled)
    }
    async fn close(&mut self) -> Result<Receipt, String> {
        self.closing = true;
        if let Some(router) = &self.router {
            router.verify_before_close(&self.progress).await?;
        }
        if let Some(device) = &self.device {
            cleanup_ready(self.exposed, self.quiesced, Arc::strong_count(device))?;
            if self.original.is_none() {
                self.original = Some(OwnedLinkName {
                    index: device.if_index().map_err(|e| e.to_string())?,
                    name: device.name().map_err(|e| e.to_string())?,
                });
            }
            self.exact_device()?;
            let link = self
                .original
                .clone()
                .ok_or("Original consumer link missing")?;
            self.record("disable-intent", &json!({"enabled": false}))?;
            let result = self
                .device
                .as_ref()
                .ok_or("Original TUN missing")?
                .enabled(false)
                .map_err(|e| e.to_string());
            self.record("disable-result", &json!({"result": result}))?;
            result?;
            require_flags(&link, false)?;
            self.enabled = false;
            let rows = route_rows(&self.spec, &self.progress).await?;
            if delete_owned(self.route, &rows, &self.spec, &link)? {
                let removed = self
                    .command(route_arguments("del", &self.spec, &link))
                    .await?;
                self.record(
                    "route-remove-result",
                    &serde_json::to_value(&removed).map_err(|e| e.to_string())?,
                )?;
                if !removed.successful() {
                    return Err("Original consumer route removal failed".into());
                }
            }
            if !route_rows(&self.spec, &self.progress).await?.is_empty() {
                return Err("Selected consumer route still exists; original owner retained".into());
            }
            self.route = RouteOwnership::Removed;
            self.record("tun-close-intent", &json!({"ifindex": link.index}))?;
            self.device.take();
        }
        if let Some(link) = &self.original {
            confirm_original_link_and_local_routes_gone(
                link,
                self.spec.fields().local_address,
                &self.progress,
            )
            .await?;
            if !route_rows(&self.spec, &self.progress).await?.is_empty() {
                return Err("Selected prefix appeared during original consumer closure".into());
            }
        }
        if self.router.is_some() {
            router::remove(self).await?;
        }
        self.journal.record(
            "closed.json",
            &json!({"format": FORMAT, "spec": self.spec.fields(), "network_closed": true}),
        )?;
        self.closed = true;
        self.allocator.take();
        Ok(Receipt::Closed)
    }
}
fn check_current(spec: &Spec, underlays: &[IpAddr]) -> Result<(), String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_millis();
    spec.check_live(u64::try_from(now).map_err(|_| "Current time exceeds subnet clock")?)?;
    valid_underlays(spec, underlays)
}
fn valid_underlays(spec: &Spec, underlays: &[IpAddr]) -> Result<(), String> {
    if underlays != spec.fields().underlays.as_slice()
        || underlays.is_empty()
        || underlays.len() > 128
        || underlays.iter().collect::<BTreeSet<_>>().len() != underlays.len()
        || underlays.iter().any(|address| {
            address.is_unspecified()
                || address.is_multicast()
                || match address {
                    IpAddr::V4(ip) => {
                        *ip == spec.fields().local_address || spec.fields().prefix.contains(*ip)
                    }
                    IpAddr::V6(_) => false,
                }
        })
    {
        return Err(
            "Current protected transport underlays are missing or overlap selected subnet".into(),
        );
    }
    Ok(())
}
fn cleanup_ready(exposed: bool, quiesced: bool, references: usize) -> Result<(), String> {
    if references != 1 || (exposed && !quiesced) {
        return Err("Original packet tasks must join and release their TUN before cleanup".into());
    }
    Ok(())
}
fn delete_owned(
    ownership: RouteOwnership,
    rows: &[Value],
    spec: &Spec,
    link: &OwnedLinkName,
) -> Result<bool, String> {
    if rows.is_empty() {
        return Ok(false);
    }
    if ownership != RouteOwnership::Owned || rows.len() != 1 || !exact_route(&rows[0], spec, link) {
        return Err(
            "Consumer route changed or add outcome unknown; no observed route is adopted".into(),
        );
    }
    Ok(true)
}
fn prefix_text(prefix: Ipv4Prefix) -> String {
    format!("{}/{}", prefix.network(), prefix.length())
}
fn route_prefix(spec: &Spec) -> Ipv4Prefix {
    if spec.fields().role == Role::Router {
        Ipv4Prefix::new(spec.fields().consumer_address, 32).expect("IPv4 host prefix")
    } else {
        spec.fields().prefix
    }
}
fn route_arguments(action: &str, spec: &Spec, link: &OwnedLinkName) -> Vec<String> {
    vec![
        "-4".into(),
        "route".into(),
        action.into(),
        prefix_text(route_prefix(spec)),
        "table".into(),
        "main".into(),
        "dev".into(),
        link.name.clone(),
        "src".into(),
        spec.fields().local_address.to_string(),
        "scope".into(),
        "link".into(),
        "proto".into(),
        "192".into(),
    ]
}
fn observed_prefix(row: &Value) -> Result<Ipv4Prefix, String> {
    let dst = row
        .get("dst")
        .and_then(Value::as_str)
        .ok_or("Missing IPv4 route destination")?;
    if dst == "default" {
        return Ipv4Prefix::new(Ipv4Addr::UNSPECIFIED, 0).map_err(|_| "Invalid default".into());
    }
    let (address, bits) = match dst.split_once('/') {
        Some((address, bits)) => (address, bits.parse::<u8>().map_err(|e| e.to_string())?),
        None => (dst, 32),
    };
    Ipv4Prefix::new(
        address.parse::<Ipv4Addr>().map_err(|e| e.to_string())?,
        bits,
    )
    .map_err(|_| "Invalid observed IPv4 prefix".into())
}
fn exact_route(row: &Value, spec: &Spec, link: &OwnedLinkName) -> bool {
    let Some(object) = row.as_object() else {
        return false;
    };
    object.keys().all(|key| {
        matches!(
            key.as_str(),
            "dst" | "table" | "dev" | "prefsrc" | "scope" | "protocol" | "flags" | "type"
        )
    }) && observed_prefix(row).ok() == Some(route_prefix(spec))
        && row
            .get("table")
            .is_none_or(|v| integer(Some(v)) == Some(254))
        && row.get("dev").and_then(Value::as_str) == Some(link.name.as_str())
        && row.get("prefsrc").and_then(Value::as_str)
            == Some(spec.fields().local_address.to_string().as_str())
        && integer(row.get("protocol")) == Some(192)
        && row
            .get("scope")
            .is_some_and(|v| v.as_str() == Some("link") || integer(Some(v)) == Some(253))
        && row
            .get("type")
            .is_none_or(|v| v.as_str() == Some("unicast"))
        && row.get("flags").is_none_or(|v| {
            v.as_array()
                .is_some_and(|a| a.iter().all(|v| v.as_str() == Some("linkdown")))
        })
}
fn exact_local_route(row: &Value, spec: &Spec, link: &OwnedLinkName) -> bool {
    row.as_object().is_some_and(|object| {
        object.keys().all(|key| {
            matches!(
                key.as_str(),
                "dst" | "table" | "dev" | "prefsrc" | "scope" | "protocol" | "flags" | "type"
            )
        })
    }) && row.get("flags").is_none_or(|v| {
        v.as_array()
            .is_some_and(|a| a.iter().all(|v| v.as_str() == Some("linkdown")))
    }) && row.get("dev").and_then(Value::as_str) == Some(link.name.as_str())
        && row.get("type").and_then(Value::as_str) == Some("local")
        && integer(row.get("table")) == Some(255)
        && integer(row.get("protocol")) == Some(2)
        && row
            .get("scope")
            .is_some_and(|v| v.as_str() == Some("host") || integer(Some(v)) == Some(254))
        && row.get("prefsrc").and_then(Value::as_str)
            == Some(spec.fields().local_address.to_string().as_str())
        && observed_prefix(row)
            .is_ok_and(|p| p.length() == 32 && p.network() == spec.fields().local_address)
}
fn conflicts(
    spec: &Spec,
    own: Option<&OwnedLinkName>,
    own_route: bool,
    routes: &[Value],
    addresses: &[Value],
) -> Result<(), String> {
    for row in addresses {
        let infos = row
            .get("addr_info")
            .and_then(Value::as_array)
            .ok_or("Missing IPv4 address observations")?;
        let is_own = own.is_some_and(|link| {
            integer(row.get("ifindex")) == Some(link.index)
                && row.get("ifname").and_then(Value::as_str) == Some(link.name.as_str())
        });
        if is_own {
            continue;
        } // Exact owned row is independently verified before this path.
        for info in infos {
            let address = info
                .get("local")
                .and_then(Value::as_str)
                .ok_or("Missing IPv4 local address")?
                .parse::<Ipv4Addr>()
                .map_err(|e| e.to_string())?;
            if address == spec.fields().local_address || spec.fields().prefix.contains(address) {
                return Err(
                    "Selected consumer prefix or overlay address already belongs to another link"
                        .into(),
                );
            }
        }
    }
    for row in routes {
        if let Some(link) = own {
            if exact_local_route(row, spec, link) || (own_route && exact_route(row, spec, link)) {
                continue;
            }
            if row.get("dev").and_then(Value::as_str) == Some(link.name.as_str()) {
                return Err("Unexpected route on original consumer TUN".into());
            }
        }
        let prefix = observed_prefix(row)?;
        if prefix.length() != 0
            && (prefix.contains(spec.fields().local_address)
                || prefix.overlaps(spec.fields().prefix))
        {
            return Err(
                "Selected consumer prefix or overlay return route conflicts with existing routing"
                    .into(),
            );
        }
    }
    Ok(())
}
async fn address_rows(progress: &watch::Sender<String>) -> Result<Vec<Value>, String> {
    read_json(
        &["-j".into(), "-4".into(), "address".into(), "show".into()],
        progress,
    )
    .await
}
async fn verify_address(
    spec: &Spec,
    link: &OwnedLinkName,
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
        || integer(rows[0].get("mtu")) != Some(u32::from(spec.fields().mtu))
    {
        return Err("Original consumer address observation changed link or MTU".into());
    }
    let infos = rows[0]
        .get("addr_info")
        .and_then(Value::as_array)
        .ok_or("Missing owned address list")?;
    if infos.len() != 1
        || infos[0].get("local").and_then(Value::as_str)
            != Some(spec.fields().local_address.to_string().as_str())
        || integer(infos[0].get("prefixlen")) != Some(32)
        || infos[0].get("noprefixroute").and_then(Value::as_bool) != Some(true)
    {
        return Err("Consumer address is not exact /32 noprefixroute".into());
    }
    Ok(())
}
fn require_flags(link: &OwnedLinkName, enabled: bool) -> Result<(), String> {
    let flags = std::fs::read_to_string(format!("/sys/class/net/{}/flags", link.name))
        .map_err(|e| e.to_string())?;
    let up = u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16)
        .map_err(|e| e.to_string())?
        & 1
        != 0;
    if up != enabled {
        return Err("Original consumer TUN has unexpected IFF_UP state".into());
    }
    Ok(())
}
async fn route_rows(spec: &Spec, progress: &watch::Sender<String>) -> Result<Vec<Value>, String> {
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
            prefix_text(route_prefix(spec)),
        ],
        progress,
    )
    .await
}
async fn require_exact_route(
    spec: &Spec,
    link: &OwnedLinkName,
    progress: &watch::Sender<String>,
) -> Result<(), String> {
    let rows = route_rows(spec, progress).await?;
    if rows.len() != 1 || !exact_route(&rows[0], spec, link) {
        return Err("Original consumer route not exactly observed".into());
    }
    Ok(())
}
fn consumer_directory() -> Result<File, String> {
    match std::fs::DirBuilder::new().mode(0o700).create(CONSUMERS) {
        Ok(()) => File::open(ROOT)
            .and_then(|f| f.sync_all())
            .map_err(|e| e.to_string())?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.to_string()),
    }
    trusted(Path::new(CONSUMERS), true, Some(0o700))?;
    fs::open(
        CONSUMERS,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|e| e.to_string())
}
/// All client/exit/mesh/subnet reservation entries call this under the common allocator.
/// Old incomplete journals are never adopted or inferred closed from process absence.
pub(crate) fn ensure_no_unclosed_subnet_record() -> Result<(), String> {
    match std::fs::symlink_metadata(CONSUMERS) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
        Ok(_) => trusted(Path::new(CONSUMERS), true, Some(0o700))?,
    }
    for (count, entry) in std::fs::read_dir(CONSUMERS)
        .map_err(|e| e.to_string())?
        .enumerate()
    {
        if count >= MAX_ALLOCATIONS {
            return Err("Consumer journal inventory exceeds its bound".into());
        }
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "Unrecognized consumer journal name")?;
        if !hex_id(&name, 32) {
            return Err("Unrecognized consumer journal entry".into());
        }
        trusted(&entry.path(), true, Some(0o700))?;
        let closed = read_root_record(&entry.path().join("closed.json"))?;
        let spec = Spec::new(
            serde_json::from_value(
                closed
                    .get("spec")
                    .cloned()
                    .ok_or("Missing consumer binding")?,
            )
            .map_err(|e| e.to_string())?,
        )?;
        if closed.get("format").and_then(Value::as_str) != Some(FORMAT)
            || closed.get("network_closed").and_then(Value::as_bool) != Some(true)
            || hex_bytes(&spec.fields().allocation) != name
        {
            return Err("Original consumer cleanup remains unresolved".into());
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "subnet_consumer_tests.rs"]
mod tests;
