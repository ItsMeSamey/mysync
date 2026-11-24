//! Router additions to the retained subnet owner. No global conntrack mutations.
use super::*;
use crate::subnet_helper::route_plan::{
    AddressObservation, Egress, Observation, Plan, PrepareOperation, RouteKind, RouteObservation,
    RouterFirewall,
};
use std::collections::BTreeMap;

#[path = "subnet_router_capabilities.rs"]
mod capabilities;
#[path = "subnet_router_create_receipt.rs"]
mod create_receipt;
#[path = "subnet_router_queue_check.rs"]
mod queue_check;
#[path = "subnet_router_retirement.rs"]
mod retirement;
use crate::subnet_helper::conntrack_wire::OriginalTransport;
use retirement::{CapturedFlow, MAX_FLOWS, Retirement, Tuple};
const NFT: &str = "/usr/sbin/nft";
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ownership {
    NotAttempted,
    NotCreated,
    Unknown,
    Owned,
    Removed,
}
pub(super) struct FirewallOwner {
    pub(super) firewall: RouterFirewall,
    table: String,
    generation: String,
    ownership: Ownership,
    snapshot: Option<Value>,
    retirement: Option<Retirement>,
    remove_acknowledged: bool,
}
impl FirewallOwner {
    pub(super) fn new(firewall: RouterFirewall) -> Self {
        let id = hex_bytes(&firewall.scope.allocation);
        Self {
            firewall,
            table: format!("centeral_subnet_{id}"),
            generation: format!("centeral-subnet:{id}"),
            ownership: Ownership::NotAttempted,
            snapshot: None,
            retirement: None,
            remove_acknowledged: false,
        }
    }
    pub(super) async fn verify(&self, progress: &watch::Sender<String>) -> Result<(), String> {
        if self.ownership != Ownership::Owned {
            return Err("Original router firewall is not owned".into());
        }
        let current = observe_table(&self.table, progress)
            .await?
            .ok_or("Original router firewall disappeared")?;
        self.match_snapshot(&current)?;
        capabilities::verify(self, progress).await
    }
    pub(super) async fn verify_before_prepare(
        &self,
        progress: &watch::Sender<String>,
    ) -> Result<(), String> {
        capabilities::verify(self, progress).await
    }
    pub(super) async fn verify_before_close(
        &self,
        progress: &watch::Sender<String>,
    ) -> Result<(), String> {
        if self.ownership == Ownership::Owned && !self.remove_acknowledged {
            capabilities::verify(self, progress).await?;
        }
        Ok(())
    }
    fn match_snapshot(&self, current: &Value) -> Result<u64, String> {
        let handle = table_handle(current, &self.table, &self.generation)?;
        if self.ownership != Ownership::Owned
            || self.snapshot.as_ref() != Some(&configuration(current, &self.table)?)
        {
            return Err("Original router firewall changed; observed rules are not adopted".into());
        }
        Ok(handle)
    }
}

pub(super) fn observe(
    spec: &Spec,
    tun: &OwnedLinkName,
    own_route: bool,
    routes: &[Value],
    addresses: &[Value],
) -> Result<RouterFirewall, String> {
    let forwarding =
        std::fs::read_to_string("/proc/sys/net/ipv4/ip_forward").map_err(|e| e.to_string())?;
    observe_rows(
        spec,
        tun,
        own_route,
        routes,
        addresses,
        forwarding.trim() == "1",
    )
}
fn observe_rows(
    spec: &Spec,
    tun: &OwnedLinkName,
    own_route: bool,
    rows: &[Value],
    address_rows: &[Value],
    forwarding: bool,
) -> Result<RouterFirewall, String> {
    let mut addresses = Vec::new();
    let mut links = BTreeMap::new();
    for row in address_rows {
        let link = OwnedLinkName {
            index: integer(row.get("ifindex")).ok_or("Missing router interface index")?,
            name: row
                .get("ifname")
                .and_then(Value::as_str)
                .ok_or("Missing router interface name")?
                .into(),
        };
        if !link.valid() || links.insert(link.name.clone(), link.clone()).is_some() {
            return Err("Ambiguous router interface identity".into());
        }
        let infos = row
            .get("addr_info")
            .and_then(Value::as_array)
            .ok_or("Missing router interface addresses")?;
        if link == *tun {
            continue;
        } // The original TUN row is independently verified by the owner.
        if link.index == tun.index || link.name == tun.name {
            return Err("Router TUN identity changed".into());
        }
        for info in infos {
            let address = info
                .get("local")
                .and_then(Value::as_str)
                .ok_or("Missing router local address")?
                .parse::<Ipv4Addr>()
                .map_err(|e| e.to_string())?;
            addresses.push(AddressObservation {
                address,
                link: link.clone(),
            });
        }
    }
    let mut routes = Vec::new();
    let mut candidates = Vec::new();
    for row in rows {
        if exact_local_route(row, spec, tun) || (own_route && exact_route(row, spec, tun)) {
            continue;
        }
        let object = row.as_object().ok_or("Invalid router route observation")?;
        // Every unexpected route on our retained TUN is an ownership conflict,
        // even when its destination is outside the approved subnet.
        if row.get("dev").and_then(Value::as_str) == Some(tun.name.as_str()) {
            return Err("Unexpected route on original router TUN".into());
        }
        // Nested nexthops or unresolved nexthop IDs may still reference our
        // original TUN even without a top-level dev. Do not infer disjointness.
        if object.contains_key("nexthops") || object.contains_key("nhid") {
            return Err(
                "Router cannot verify ownership of multipath or indirect nexthop routes".into(),
            );
        }
        let prefix = observed_prefix(row)?;
        let fields = spec.fields();
        let relevant = prefix.overlaps(fields.prefix)
            || prefix.contains(fields.local_address)
            || prefix.contains(fields.consumer_address)
            || fields.underlays.iter().any(|address| match address {
                std::net::IpAddr::V4(address) => prefix.contains(*address),
                std::net::IpAddr::V6(_) => false,
            });
        // A disjoint route cannot choose this subnet's egress, capture the
        // return address, or redirect its bound underlay. Preserve it untouched.
        // Default routes remain relevant; malformed prefixes cannot prove disjointness.
        if !relevant {
            continue;
        }
        if !object.keys().all(|key| {
            matches!(
                key.as_str(),
                "dst"
                    | "dev"
                    | "table"
                    | "type"
                    | "scope"
                    | "gateway"
                    | "prefsrc"
                    | "protocol"
                    | "metric"
                    | "flags"
            )
        }) || row
            .get("flags")
            .is_some_and(|v| !v.as_array().is_some_and(Vec::is_empty))
        {
            return Err("Unsupported router route selectors or link state".into());
        }
        let name = row
            .get("dev")
            .and_then(Value::as_str)
            .ok_or("Router route has no exact interface")?;
        let link = links
            .get(name)
            .ok_or("Router route interface is not observed")?
            .clone();
        if link == *tun {
            return Err("Unexpected route on original router TUN".into());
        }
        let table = row.get("table").map_or(Ok(254), |v| {
            integer(Some(v)).ok_or("Invalid router route table")
        })?;
        let kind = match row.get("type").and_then(Value::as_str).unwrap_or("unicast") {
            "unicast" => RouteKind::Unicast,
            "local" => RouteKind::Local,
            "broadcast" => RouteKind::Broadcast,
            _ => return Err("Unsupported router route type".into()),
        };
        let route = RouteObservation {
            prefix,
            link: link.clone(),
            table,
            kind,
            gateway: row
                .get("gateway")
                .map(|v| {
                    v.as_str()
                        .ok_or("Invalid router gateway")?
                        .parse::<Ipv4Addr>()
                        .map_err(|_| "Invalid router gateway")
                })
                .transpose()?,
            link_scope: row
                .get("scope")
                .is_some_and(|v| v.as_str() == Some("link") || integer(Some(v)) == Some(253)),
        };
        if route.kind == RouteKind::Unicast
            && route.table == 254
            && route.link_scope
            && route.gateway.is_none()
            && route.prefix.length() != 0
            && route.prefix.length() <= spec.fields().prefix.length()
            && route.prefix.contains(spec.fields().prefix.network())
        {
            let eligible: Vec<_> = addresses
                .iter()
                .filter(|a| a.link == link && route.prefix.contains(a.address))
                .collect();
            let source = if let Some(source) = row.get("prefsrc") {
                let source = source
                    .as_str()
                    .ok_or("Invalid preferred router source")?
                    .parse::<Ipv4Addr>()
                    .map_err(|e| e.to_string())?;
                if !eligible.iter().any(|a| a.address == source) {
                    return Err("Router preferred source is not on its original interface".into());
                }
                source
            } else {
                if eligible.len() != 1 {
                    return Err("Router egress source is ambiguous".into());
                }
                eligible[0].address
            };
            candidates.push(Egress { link, source });
        }
        routes.push(route);
    }
    if candidates.len() != 1 {
        return Err("Router needs exactly one direct connected egress".into());
    }
    addresses.sort_by_key(|a| (a.address, a.link.index, a.link.name.clone()));
    addresses.dedup();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_millis();
    let plan = Plan::build(
        spec,
        tun.clone(),
        &Observation {
            addresses,
            routes,
            underlays: spec
                .fields()
                .underlays
                .iter()
                .filter_map(|ip| match ip {
                    IpAddr::V4(ip) => Some(*ip),
                    _ => None,
                })
                .collect(),
            ordinary_policy_rules: true,
            ipv4_forwarding: forwarding,
            egress: candidates.pop(),
        },
        u64::try_from(now).map_err(|_| "Subnet clock overflow")?,
    )?;
    plan.prepare()
        .iter()
        .find_map(|step| match step {
            PrepareOperation::InstallOwnedFirewall(f) => Some(f.clone()),
            _ => None,
        })
        .ok_or_else(|| "Router firewall plan missing".into())
}

const KEY: &str = "ct original ip saddr . ct original ip daddr . ct protocol . ct original proto-src . ct original proto-dst . ct reply ip saddr . ct reply ip daddr . ct protocol . ct reply proto-src . ct reply proto-dst . ct id";
fn script(owner: &FirewallOwner) -> String {
    let f = &owner.firewall;
    let s = &f.scope;
    let tun = format!("iif {} iifname \"{}\"", s.tun.index, s.tun.name);
    let out_tun = format!("oif {} oifname \"{}\"", s.tun.index, s.tun.name);
    let egress = format!(
        "oif {} oifname \"{}\"",
        s.egress.link.index, s.egress.link.name
    );
    let in_egress = format!(
        "iif {} iifname \"{}\"",
        s.egress.link.index, s.egress.link.name
    );
    let prefix = prefix_text(s.prefix);
    let original = format!(
        "{tun} {egress} ip saddr {} ip daddr {prefix} ct direction original ct original ip saddr {} ct original ip daddr {prefix} ct original zone 0 ct reply zone 0",
        s.consumer, s.consumer
    );
    let translated = format!(
        "{tun} {egress} ip saddr {} ip daddr {prefix} ct direction original ct original ip saddr {} ct original ip daddr {prefix} ct reply ip daddr {} ct original zone 0 ct reply zone 0",
        s.egress.source, s.consumer, s.egress.source
    );
    let denied = denied_addresses(owner);
    let mut rules = String::new();
    for ip in denied {
        rules.push_str(&format!(
            "{tun} ip daddr {ip} drop; {out_tun} ip saddr {ip} drop;\n"
        ));
    }
    // Before the first NAT transformation the full reply key has not been recorded.
    // Only a new unconfirmed object from this exact TUN may reach the learning chain.
    // nftables 1.1.1 lacks status names for IPS_HELPER (1<<13),
    // IPS_OFFLOAD (1<<14), and IPS_HW_OFFLOAD (1<<15). Linux UAPI's
    // numeric mask preserves those checks without relying on newer symbols.
    rules.push_str(&format!("{original} ct status & (confirmed | dnat | 0xe000) == 0 ct state new accept;\n{original} {KEY} @flows accept;\n{in_egress} {out_tun} ip saddr {prefix} ip daddr {consumer} ct direction reply ct state established,related {KEY} @flows accept;\nct direction reply {KEY} @flows drop;\n{tun} drop; {out_tun} drop;\n", consumer=s.consumer));
    format!(
        "create table inet {table} {{ comment \"{generation}\";\nset flows {{ typeof {KEY}; flags dynamic; size {MAX_FLOWS}; }}\nchain host {{ type filter hook input priority filter; policy accept; {tun} drop; ct direction reply {KEY} @flows drop; }}\nchain local {{ type filter hook output priority filter; policy accept; {out_tun} drop; ct direction reply {KEY} @flows drop; }}\nchain transit {{ type filter hook forward priority filter; policy accept; {rules} }}\nchain translate {{ type nat hook postrouting priority srcnat; policy accept; {original} snat ip to {source}; }}\nchain learn {{ type filter hook postrouting priority 101; policy accept; {translated} ct status & confirmed == 0 ct state new add @flows {{ {KEY} }}; {translated} {KEY} @flows accept; {tun} drop; }}\n}}",
        table = owner.table,
        generation = owner.generation,
        source = s.egress.source
    )
}
fn denied_addresses(owner: &FirewallOwner) -> Vec<Ipv4Addr> {
    let mut denied = owner.firewall.denied_local_addresses.clone();
    let prefix = owner.firewall.scope.prefix;
    if prefix.length() < 31 {
        denied.push(prefix.network());
        denied.push(Ipv4Addr::from(
            u32::from(prefix.network()) | (u32::MAX >> prefix.length()),
        ));
    }
    denied.sort_unstable();
    denied.dedup();
    denied
}
fn configuration(current: &Value, table: &str) -> Result<Value, String> {
    let mut result = current.clone();
    let rows = result
        .get_mut("nftables")
        .and_then(Value::as_array_mut)
        .ok_or("Missing nft table configuration")?;
    let mut sets = 0;
    for row in rows.iter_mut() {
        if let Some(set) = row.get_mut("set") {
            if set.get("name").and_then(Value::as_str) != Some("flows")
                || set.get("table").and_then(Value::as_str) != Some(table)
            {
                return Err("Unexpected router firewall set".into());
            }
            let set = set.as_object_mut().ok_or("Invalid router flow set")?;
            set.remove("elem");
            set.remove("count");
            sets += 1;
        }
    }
    if sets != 1 {
        return Err("Original router flow set missing or duplicated".into());
    }
    // List and create-echo inventories order independent objects differently.
    // Stable sorting keeps the execution order of rules within each chain.
    let mut keyed = rows
        .iter()
        .map(|row| {
            let object = row.as_object().ok_or("Invalid router configuration row")?;
            if object.len() != 1 {
                return Err("Ambiguous router configuration row");
            }
            let (kind, body) = object
                .iter()
                .next()
                .ok_or("Empty router configuration row")?;
            let (order, name) = match kind.as_str() {
                "table" => (0, body.get("name")),
                "chain" => (1, body.get("name")),
                "set" => (2, body.get("name")),
                "rule" => (3, body.get("chain")),
                _ => return Err("Unexpected router configuration object"),
            };
            let name = name
                .and_then(Value::as_str)
                .ok_or("Unnamed router configuration object")?;
            Ok(((order, name.to_owned()), row.clone()))
        })
        .collect::<Result<Vec<_>, &str>>()?;
    keyed.sort_by(|left, right| left.0.cmp(&right.0));
    *rows = keyed.into_iter().map(|(_, row)| row).collect();
    Ok(result)
}
fn captured(current: &Value, owner: &FirewallOwner) -> Result<Vec<CapturedFlow>, String> {
    owner.match_snapshot(current)?;
    let set = entries(current)?
        .iter()
        .filter_map(|v| v.get("set"))
        .find(|v| v.get("name").and_then(Value::as_str) == Some("flows"))
        .ok_or("Original router flow set missing")?;
    let elements = match set.get("elem") {
        None => return Ok(vec![]),
        Some(v) => v.as_array().ok_or("Invalid router flow elements")?,
    };
    if elements.len() > MAX_FLOWS {
        return Err("Original router flow inventory exceeds bound".into());
    }
    let mut flows = Vec::new();
    for element in elements {
        let values = element
            .get("concat")
            .and_then(Value::as_array)
            .filter(|v| v.len() == 11)
            .ok_or("Invalid captured flow key")?;
        let flow = CapturedFlow {
            original: captured_tuple(&values[..5])?,
            reply: captured_tuple(&values[5..10])?,
            id: values[10]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .ok_or("Invalid captured CT id")?
                // nft's CT ID datatype imports the raw key bytes as big-endian.
                // Restore those opaque bytes; this is not the kernel's host integer.
                .to_be_bytes(),
        };
        let scope = &owner.firewall.scope;
        if flow.original.source != scope.consumer
            || !crate::subnet_helper::spec::prefix_host(scope.prefix, flow.original.destination)
            || owner
                .firewall
                .denied_local_addresses
                .contains(&flow.original.destination)
            || flow.reply.source != flow.original.destination
            || flow.reply.destination != scope.egress.source
            || transport_number(flow.original.transport) != transport_number(flow.reply.transport)
        {
            return Err("Captured flow escaped original router scope".into());
        }
        if flows.contains(&flow) {
            return Err("Repeated captured router flow".into());
        }
        flows.push(flow);
    }
    Ok(flows)
}
fn transport_number(t: OriginalTransport) -> u8 {
    match t {
        OriginalTransport::Tcp { .. } => 6,
        OriginalTransport::Udp { .. } => 17,
        OriginalTransport::Icmp { .. } => 1,
    }
}
fn captured_tuple(values: &[Value]) -> Result<Tuple, String> {
    let ip = |i: usize| {
        values[i]
            .as_str()
            .ok_or("Captured IP absent")?
            .parse::<Ipv4Addr>()
            .map_err(|_| "Invalid captured IP")
    };
    let number = |i: usize| {
        values[i]
            .as_u64()
            .and_then(|v| u16::try_from(v).ok())
            .ok_or("Invalid captured transport field")
    };
    let source = number(3)?;
    let destination = number(4)?;
    let transport = match number(2)? {
        6 => OriginalTransport::Tcp {
            source,
            destination,
        },
        17 => OriginalTransport::Udp {
            source,
            destination,
        },
        1 => {
            let [kind, code] = destination.to_be_bytes();
            OriginalTransport::Icmp {
                id: source,
                kind,
                code,
            }
        }
        _ => return Err("Unsupported captured transport".into()),
    };
    Ok(Tuple {
        source: ip(0)?,
        destination: ip(1)?,
        transport,
    })
}
async fn nft(arguments: &[String], progress: &watch::Sender<String>) -> Result<Value, String> {
    let receipt = run_fixed_program(NFT, arguments, progress).await;
    if !receipt.successful() {
        return Err(format!(
            "Owned nft observation did not close successfully: {receipt:?}"
        ));
    }
    serde_json::from_str(&receipt.stdout).map_err(|e| e.to_string())
}
fn entries(value: &Value) -> Result<&[Value], String> {
    value
        .get("nftables")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| "Missing nft JSON inventory".into())
}
async fn observe_table(
    name: &str,
    progress: &watch::Sender<String>,
) -> Result<Option<Value>, String> {
    let tables = nft(&["-j".into(), "list".into(), "tables".into()], progress).await?;
    let present = entries(&tables)?
        .iter()
        .filter_map(|v| v.get("table"))
        .any(|t| {
            t.get("family").and_then(Value::as_str) == Some("inet")
                && t.get("name").and_then(Value::as_str) == Some(name)
        });
    if !present {
        return Ok(None);
    }
    let mut table = nft(
        &[
            "-j".into(),
            "-a".into(),
            "-n".into(),
            "list".into(),
            "table".into(),
            "inet".into(),
            name.into(),
        ],
        progress,
    )
    .await?;
    // Version metadata is not a kernel resource identity. No counters are installed.
    table
        .get_mut("nftables")
        .and_then(Value::as_array_mut)
        .ok_or("Missing nft table snapshot")?
        .retain(|entry| entry.get("metainfo").is_none());
    Ok(Some(table))
}
fn table_handle(value: &Value, name: &str, generation: &str) -> Result<u64, String> {
    let tables: Vec<_> = entries(value)?
        .iter()
        .filter_map(|v| v.get("table"))
        .collect();
    if tables.len() != 1
        || tables[0].get("family").and_then(Value::as_str) != Some("inet")
        || tables[0].get("name").and_then(Value::as_str) != Some(name)
        || tables[0].get("comment").and_then(Value::as_str) != Some(generation)
    {
        return Err("Router firewall generation changed".into());
    }
    tables[0]
        .get("handle")
        .and_then(Value::as_u64)
        .filter(|h| *h != 0)
        .ok_or_else(|| "Missing original router table handle".into())
}

/// Read-only status of the exact retained table; never changes admission or witnesses.
pub(super) async fn capacity(state: &State) -> Result<u16, String> {
    let owner = state
        .router
        .as_ref()
        .ok_or("Original router owner absent")?;
    let snapshot = observe_table(&owner.table, &state.progress)
        .await?
        .ok_or("Original router table absent")?;
    let count = captured(&snapshot, owner)?.len();
    u16::try_from(count).map_err(|_| "Router capacity observation exceeds bound".into())
}

pub(super) async fn install(state: &mut State) -> Result<(), String> {
    let owner = state
        .router
        .as_ref()
        .ok_or("Router firewall owner missing")?;
    if owner.ownership != Ownership::NotAttempted {
        return Err("Router firewall create is never replayed".into());
    }
    capabilities::verify(owner, &state.progress).await?;
    if observe_table(&owner.table, &state.progress)
        .await?
        .is_some()
    {
        return Err("Router firewall name already exists; no adoption".into());
    }
    let arguments = vec![
        "-j".into(),
        "-a".into(),
        "-n".into(),
        "-e".into(),
        script(owner),
    ];
    state.record("firewall-create-intent", &json!({"arguments": arguments}))?;
    state.exact_device()?;
    state
        .router
        .as_mut()
        .ok_or("Router firewall owner missing")?
        .ownership = Ownership::Unknown;
    state.command_inflight = true;
    let receipt = run_fixed_program(NFT, &arguments, &state.progress).await;
    state.command_inflight = false;
    // Capture original kernel identity before a journal or later observation can fail.
    // A lost/invalid echo never permits adoption of a subsequently listed table.
    let retained = create_receipt::retain(
        state
            .router
            .as_mut()
            .ok_or("Router firewall owner missing")?,
        &receipt,
    );
    state.record(
        "firewall-create-result",
        &serde_json::to_value(&receipt).map_err(|e| e.to_string())?,
    )?;
    retained?;
    let owner = state
        .router
        .as_ref()
        .ok_or("Router firewall owner missing")?;
    let snapshot = observe_table(&owner.table, &state.progress)
        .await?
        .ok_or("Created router firewall is absent")?;
    owner.match_snapshot(&snapshot)?;
    state.record("firewall-owned-snapshot", &snapshot)
}
pub(super) async fn remove(state: &mut State) -> Result<(), String> {
    let owner = state
        .router
        .as_ref()
        .ok_or("Router firewall owner missing")?;
    if matches!(
        owner.ownership,
        Ownership::NotAttempted | Ownership::NotCreated | Ownership::Removed
    ) {
        state
            .router
            .as_mut()
            .ok_or("Router firewall owner missing")?
            .ownership = Ownership::Removed;
        return Ok(());
    }
    let Some(current) = observe_table(&owner.table, &state.progress).await? else {
        if !absence_closes_owner(owner.ownership, owner.remove_acknowledged) {
            return Err("Original router flow witness disappeared before acknowledged retirement; owner retained".into());
        }
        state
            .router
            .as_mut()
            .ok_or("Router firewall owner missing")?
            .ownership = Ownership::Removed;
        return Ok(());
    };
    let handle = owner.match_snapshot(&current)?;
    // State calls this only after original userspace joins, route removal, and
    // completed last-descriptor destruction. No unconfirmed producer remains.
    if owner.retirement.is_none() {
        let flows = captured(&current, owner)?;
        state
            .router
            .as_mut()
            .ok_or("Router firewall owner missing")?
            .retirement = Some(Retirement::new(flows)?);
    }
    state
        .router
        .as_mut()
        .ok_or("Router firewall owner missing")?
        .retirement
        .as_mut()
        .ok_or("Original retirement owner missing")?
        .finish()
        .await?;
    // Do not delete a replaced table even after every recorded flow was retired.
    let owner = state
        .router
        .as_ref()
        .ok_or("Router firewall owner missing")?;
    owner.verify(&state.progress).await?;
    let arguments = vec![
        "delete".into(),
        "table".into(),
        "inet".into(),
        "handle".into(),
        handle.to_string(),
    ];
    state.record(
        "firewall-remove-intent",
        &json!({"arguments": arguments, "snapshot": current}),
    )?;
    state.command_inflight = true;
    let receipt = run_fixed_program(NFT, &arguments, &state.progress).await;
    state.command_inflight = false;
    if receipt.successful() {
        state
            .router
            .as_mut()
            .ok_or("Router firewall owner missing")?
            .remove_acknowledged = true;
    }
    state.record(
        "firewall-remove-result",
        &serde_json::to_value(&receipt).map_err(|e| e.to_string())?,
    )?;
    if !receipt.successful() {
        return Err("Original router firewall removal failed or unknown".into());
    }
    let owner = state
        .router
        .as_mut()
        .ok_or("Router firewall owner missing")?;
    if observe_table(&owner.table, &state.progress)
        .await?
        .is_some()
    {
        return Err("Router firewall remains; owner retained".into());
    }
    owner.ownership = Ownership::Removed;
    Ok(())
}

fn absence_closes_owner(ownership: Ownership, remove_acknowledged: bool) -> bool {
    matches!(
        ownership,
        Ownership::NotAttempted | Ownership::NotCreated | Ownership::Removed
    ) || (ownership == Ownership::Owned && remove_acknowledged)
}

#[cfg(test)]
#[path = "subnet_router_tests.rs"]
mod tests;
