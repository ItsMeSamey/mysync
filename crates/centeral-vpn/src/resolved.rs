//! Private Linux client DNS adapter. No global resolver configuration is changed.
//! The coordinator must retain this owner and its original TUN until all operations and cleanup
//! finish. This module does not install routes, grant consent, or establish transport coverage.
#![forbid(unsafe_code)]

pub(crate) mod mesh;

use std::{net::IpAddr, sync::Arc};
use tokio::task::JoinHandle;
use tun_rs::AsyncDevice;
use zbus::{Connection, Proxy};

const SERVICE: &str = "org.freedesktop.resolve1";
const MANAGER_PATH: &str = "/org/freedesktop/resolve1";
const AF_INET: i32 = 2;
const AF_INET6: i32 = 10;

fn valid_dns(dns: &[IpAddr]) -> bool {
    !dns.is_empty()
        && dns.len() <= 8
        && dns.iter().enumerate().all(|(index, ip)| {
            !dns[..index].contains(ip)
                && !ip.is_unspecified()
                && !ip.is_loopback()
                && !ip.is_multicast()
                && match ip {
                    IpAddr::V4(ip) => !ip.is_broadcast() && !ip.is_link_local(),
                    IpAddr::V6(ip) => !ip.is_unicast_link_local() && ip.to_ipv4_mapped().is_none(),
                }
        })
}
fn wire_dns(dns: &[IpAddr]) -> Vec<(i32, Vec<u8>)> {
    dns.iter()
        .map(|ip| match ip {
            IpAddr::V4(ip) => (AF_INET, ip.octets().to_vec()),
            IpAddr::V6(ip) => (AF_INET6, ip.octets().to_vec()),
        })
        .collect()
}

#[zbus::proxy(
    interface = "org.freedesktop.resolve1.Manager",
    default_service = "org.freedesktop.resolve1",
    default_path = "/org/freedesktop/resolve1"
)]
trait ResolveManager {
    #[zbus(property, name = "DNS")]
    fn dns(&self) -> zbus::Result<Vec<(i32, i32, Vec<u8>)>>;
    #[zbus(property)]
    fn domains(&self) -> zbus::Result<Vec<(i32, String, bool)>>;
    #[zbus(property)]
    fn resolv_conf_mode(&self) -> zbus::Result<String>;
    fn get_link(&self, ifindex: i32) -> zbus::Result<zbus::zvariant::OwnedObjectPath>;
    #[zbus(name = "SetLinkDNS")]
    fn set_link_dns(&self, ifindex: i32, addresses: Vec<(i32, Vec<u8>)>) -> zbus::Result<()>;
    fn set_link_domains(&self, ifindex: i32, domains: Vec<(String, bool)>) -> zbus::Result<()>;
    fn set_link_default_route(&self, ifindex: i32, enabled: bool) -> zbus::Result<()>;
    fn revert_link(&self, ifindex: i32) -> zbus::Result<()>;
}

#[zbus::proxy(
    interface = "org.freedesktop.resolve1.Link",
    default_service = "org.freedesktop.resolve1"
)]
trait ResolveLink {
    #[zbus(property, name = "DNS")]
    fn dns(&self) -> zbus::Result<Vec<(i32, Vec<u8>)>>;
    #[zbus(property)]
    fn domains(&self) -> zbus::Result<Vec<(String, bool)>>;
    #[zbus(property)]
    fn default_route(&self) -> zbus::Result<bool>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DnsPolicy {
    /// Reject concrete competing search/routing domains; leave their owners untouched.
    ExitOnly,
    /// Retain more-specific domains, reporting them in the receipt. This is split DNS.
    PreserveSplitDomains,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DomainRoute {
    /// Zero denotes system-wide configuration, not an owned interface.
    pub ifindex: i32,
    pub domain: String,
    pub route_only: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DnsAssessment {
    pub policy: DnsPolicy,
    pub retained_domains: Vec<DomainRoute>,
    pub conflicts: Vec<DomainRoute>,
}

/// Both search and route-only domains influence resolved's longest-suffix selection.
/// A foreign root domain competes even under split-DNS policy and would duplicate queries.
pub fn assess_domains(
    policy: DnsPolicy,
    own_ifindex: i32,
    dns_links: &[i32],
    domains: &[DomainRoute],
) -> DnsAssessment {
    let mut assessment = DnsAssessment {
        policy,
        retained_domains: vec![],
        conflicts: vec![],
    };
    for route in domains {
        if route.ifindex == own_ifindex || !dns_links.contains(&route.ifindex) {
            continue;
        }
        if policy == DnsPolicy::ExitOnly || route.domain == "." {
            assessment.conflicts.push(route.clone());
        } else {
            assessment.retained_domains.push(route.clone());
        }
    }
    assessment
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DnsState {
    Untouched,
    Configuring,
    Configured,
    CleanupRequired,
    Reverting,
    Reverted,
    /// A write may still have taken effect. Neither retry nor closure is inferred.
    Ambiguous,
}

#[derive(Clone, Debug)]
pub struct DnsReceipt {
    pub resolver_owner: String,
    pub interface_index: i32,
    pub interface_name: String,
    pub assessment: DnsAssessment,
    pub reverted: bool,
}

#[derive(Clone, Debug)]
pub struct DnsFailure {
    pub reason: String,
    pub assessment: Option<DnsAssessment>,
    pub state: DnsState,
}

#[derive(Clone)]
struct OwnedLink {
    device: Arc<AsyncDevice>,
    index: i32,
    name: String,
}
impl OwnedLink {
    fn check(&self, require_down: bool) -> Result<(), String> {
        if self.device.if_index().map_err(|e| e.to_string())? != self.index as u32
            || self.device.name().map_err(|e| e.to_string())? != self.name
        {
            return Err("The original owned TUN identity changed".into());
        }
        if require_down {
            // is_running() requires BOTH IFF_UP and IFF_RUNNING and is not an IFF_UP check.
            let flags = std::fs::read_to_string(format!("/sys/class/net/{}/flags", self.name))
                .map_err(|e| format!("Cannot observe owned-link flags: {e}"))?;
            let flags = u32::from_str_radix(flags.trim().trim_start_matches("0x"), 16)
                .map_err(|e| format!("Invalid owned-link flags: {e}"))?;
            if flags & 1 != 0 {
                return Err("Configure DNS before enabling the owned TUN".into());
            }
        }
        Ok(())
    }
}

struct OperationOutput {
    connection: Option<Connection>,
    resolver_owner: Option<String>,
    expected: Option<LinkValues>,
    revert_acknowledged: bool,
    result: Result<DnsReceipt, DnsFailure>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LinkValues {
    dns: Vec<(i32, Vec<u8>)>,
    domains: Vec<(String, bool)>,
    default_route: bool,
}

#[must_use = "retain DNS ownership through ordinary RevertLink and actual operation completion"]
pub struct ResolvedLease {
    link: OwnedLink,
    dns: Vec<IpAddr>,
    policy: DnsPolicy,
    state: DnsState,
    connection: Option<Connection>,
    resolver_owner: Option<String>,
    expected: Option<LinkValues>,
    revert_acknowledged: bool,
    operation: Option<JoinHandle<OperationOutput>>,
    last_result: Option<Result<DnsReceipt, DnsFailure>>,
}
impl ResolvedLease {
    /// Caller supplies a newly created, nonpersistent, exclusively owned TUN, never an existing
    /// interface. The same Arc must be retained by its route owner; do not rename/delete/enable it
    /// while this adapter is configuring. Constructor performs only identity/flag observations.
    pub fn new_owned_down_link(
        device: Arc<AsyncDevice>,
        dns: Vec<IpAddr>,
        policy: DnsPolicy,
    ) -> Result<Self, String> {
        if !valid_dns(&dns) {
            return Err("Explicit usable DNS servers are required".into());
        }
        let index = i32::try_from(device.if_index().map_err(|e| e.to_string())?)
            .map_err(|_| "Interface index exceeds resolved API range")?;
        let name = device.name().map_err(|e| e.to_string())?;
        if index <= 0
            || name.is_empty()
            || name.len() > 15
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        {
            return Err("Invalid owned TUN identity".into());
        }
        let link = OwnedLink {
            device,
            index,
            name,
        };
        link.check(true)?;
        Ok(Self {
            link,
            dns,
            policy,
            state: DnsState::Untouched,
            connection: None,
            resolver_owner: None,
            expected: None,
            revert_acknowledged: false,
            operation: None,
            last_result: None,
        })
    }
    pub fn state(&self) -> &DnsState {
        &self.state
    }
    pub fn operation_in_flight(&self) -> bool {
        self.operation.is_some()
    }
    /// Read-only observation for the helper's retained policy monitor. This is
    /// a point-in-time result, not a permanent guarantee or a cleanup receipt.
    /// Cancelling these property reads cannot repeat a DNS mutation.
    pub async fn validate_current(&self) -> Result<DnsAssessment, String> {
        if self.operation.is_some() || self.state != DnsState::Configured {
            return Err("Owned DNS configuration is not settled".into());
        }
        self.link.check(false)?;
        let connection = self
            .connection
            .as_ref()
            .ok_or("Original resolver connection unavailable")?;
        let owner = self
            .resolver_owner
            .as_ref()
            .ok_or("Original resolver owner unavailable")?;
        let expected = self
            .expected
            .as_ref()
            .ok_or("Original DNS configuration receipt unavailable")?;
        if current_owner(connection).await.map_err(|e| e.to_string())? != *owner {
            return Err("Original resolver owner changed".into());
        }
        let manager = manager(connection, owner)
            .await
            .map_err(|e| e.to_string())?;
        if manager
            .resolv_conf_mode()
            .await
            .map_err(|e| e.to_string())?
            != "stub"
        {
            return Err("System resolver no longer reports stub mode".into());
        }
        let path = manager
            .get_link(self.link.index)
            .await
            .map_err(|e| e.to_string())?;
        let own = link_proxy(connection, owner, path)
            .await
            .map_err(|e| e.to_string())?;
        if link_values(&own).await.map_err(|e| e.to_string())? != *expected {
            return Err("Owned DNS link configuration changed".into());
        }
        let addresses = manager.dns().await.map_err(|e| e.to_string())?;
        let domains = manager
            .domains()
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|(ifindex, domain, route_only)| DomainRoute {
                ifindex,
                domain,
                route_only,
            })
            .collect::<Vec<_>>();
        let assessment = assess_domains(
            self.policy,
            self.link.index,
            &addresses.iter().map(|row| row.0).collect::<Vec<_>>(),
            &domains,
        );
        if !assessment.conflicts.is_empty() {
            return Err("DNS routing domains now conflict with the selected policy".into());
        }
        self.link.check(false)?;
        if current_owner(connection).await.map_err(|e| e.to_string())? != *owner {
            return Err("Resolver owner changed during observation".into());
        }
        Ok(assessment)
    }
    pub fn dns_cleanup_confirmed(&self) -> bool {
        self.operation.is_none() && matches!(self.state, DnsState::Untouched | DnsState::Reverted)
    }
    pub fn start_configure(&mut self) -> Result<(), String> {
        if self.operation.is_some() || self.state != DnsState::Untouched {
            return Err("DNS lease is not ready for initial configuration".into());
        }
        self.link.check(true)?;
        let link = self.link.clone();
        let dns = self.dns.clone();
        let policy = self.policy;
        self.state = DnsState::Configuring;
        self.last_result = None;
        self.operation = Some(tokio::spawn(
            async move { configure(link, dns, policy).await },
        ));
        Ok(())
    }
    pub fn start_revert(&mut self) -> Result<(), String> {
        if self.operation.is_some()
            || !matches!(self.state, DnsState::Configured | DnsState::CleanupRequired)
        {
            return Err(
                "Await the original DNS operation; ambiguous writes cannot be replayed".into(),
            );
        }
        self.link.check(false)?;
        let connection = self
            .connection
            .clone()
            .ok_or("Original resolver connection unavailable")?;
        let resolver_owner = self
            .resolver_owner
            .clone()
            .ok_or("Original resolver owner unavailable")?;
        let link = self.link.clone();
        let policy = self.policy;
        let expected = self.expected.clone();
        let revert_acknowledged = self.revert_acknowledged;
        self.state = DnsState::Reverting;
        self.last_result = None;
        self.operation = Some(tokio::spawn(async move {
            revert(
                link,
                connection,
                resolver_owner,
                policy,
                expected,
                revert_acknowledged,
            )
            .await
        }));
        Ok(())
    }
    /// Cancellation of this waiter leaves the original JoinHandle and TUN owner intact. A UI may
    /// time out this WAIT, never the underlying operation. Calling again joins that same operation.
    pub async fn wait_operation(&mut self) -> Result<DnsReceipt, DnsFailure> {
        let Some(task) = self.operation.as_mut() else {
            return self.last_result.clone().unwrap_or_else(|| {
                Err(failure("No DNS operation has started", self.state.clone()))
            });
        };
        let output = task.await;
        self.operation.take();
        let result = match output {
            Ok(output) => {
                self.connection = output.connection.or_else(|| self.connection.clone());
                self.resolver_owner = output
                    .resolver_owner
                    .or_else(|| self.resolver_owner.clone());
                self.expected = output.expected;
                self.revert_acknowledged = output.revert_acknowledged;
                output.result
            }
            Err(error) => Err(failure(
                format!("DNS owner task did not return normally: {error}"),
                DnsState::Ambiguous,
            )),
        };
        self.state = match &result {
            Ok(receipt) if receipt.reverted => DnsState::Reverted,
            Ok(_) => DnsState::Configured,
            Err(error) => error.state.clone(),
        };
        self.last_result = Some(result.clone());
        result
    }
}

fn failure(reason: impl Into<String>, state: DnsState) -> DnsFailure {
    DnsFailure {
        reason: reason.into(),
        assessment: None,
        state,
    }
}
fn write_failure(error: zbus::Error) -> DnsFailure {
    // Only an actual method-error reply (excluding timeout/no-reply) terminates the dispatched
    // operation. A transport failure cannot establish whether resolved applied the mutation.
    let terminal_reply = matches!(&error, zbus::Error::MethodError(name, _, _) if !matches!(name.as_str(), "org.freedesktop.DBus.Error.NoReply" | "org.freedesktop.DBus.Error.Timeout" | "org.freedesktop.DBus.Error.TimedOut"));
    failure(
        error.to_string(),
        if terminal_reply {
            DnsState::CleanupRequired
        } else {
            DnsState::Ambiguous
        },
    )
}
async fn current_owner(connection: &Connection) -> zbus::Result<String> {
    let bus = Proxy::new(
        connection,
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )
    .await?;
    bus.call("GetNameOwner", &(SERVICE,)).await
}
async fn manager<'a>(
    connection: &'a Connection,
    owner: &'a str,
) -> zbus::Result<ResolveManagerProxy<'a>> {
    ResolveManagerProxy::builder(connection)
        .destination(owner)?
        .path(MANAGER_PATH)?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
}
async fn link_proxy<'a>(
    connection: &'a Connection,
    owner: &'a str,
    path: zbus::zvariant::OwnedObjectPath,
) -> zbus::Result<ResolveLinkProxy<'a>> {
    let path: zbus::zvariant::ObjectPath<'a> = path.into_inner();
    ResolveLinkProxy::builder(connection)
        .destination(owner)?
        .path(path)?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
}

async fn link_values(proxy: &ResolveLinkProxy<'_>) -> zbus::Result<LinkValues> {
    Ok(LinkValues {
        dns: proxy.dns().await?,
        domains: proxy.domains().await?,
        default_route: proxy.default_route().await?,
    })
}

async fn configure(link: OwnedLink, dns: Vec<IpAddr>, policy: DnsPolicy) -> OperationOutput {
    // Builder's default method_timeout is None. This dedicated connection has no caller-supplied
    // timeout; a retained task awaits actual replies instead of canceling and replaying writes.
    let connection = match Connection::system().await {
        Ok(value) => value,
        Err(error) => {
            return OperationOutput {
                connection: None,
                resolver_owner: None,
                expected: None,
                revert_acknowledged: false,
                result: Err(failure(error.to_string(), DnsState::Untouched)),
            };
        }
    };
    let owner = match current_owner(&connection).await {
        Ok(value) => value,
        Err(error) => {
            return OperationOutput {
                connection: Some(connection),
                resolver_owner: None,
                expected: None,
                revert_acknowledged: false,
                result: Err(failure(error.to_string(), DnsState::Untouched)),
            };
        }
    };
    let mut expected = None;
    let result = configure_on(&link, &connection, &owner, dns, policy, &mut expected).await;
    OperationOutput {
        connection: Some(connection),
        resolver_owner: Some(owner),
        expected,
        revert_acknowledged: false,
        result,
    }
}
async fn configure_on(
    link: &OwnedLink,
    connection: &Connection,
    owner: &str,
    dns: Vec<IpAddr>,
    policy: DnsPolicy,
    expected: &mut Option<LinkValues>,
) -> Result<DnsReceipt, DnsFailure> {
    let untouched = |e: zbus::Error| failure(e.to_string(), DnsState::Untouched);
    let manager = manager(connection, owner).await.map_err(untouched)?;
    let mode = manager.resolv_conf_mode().await.map_err(untouched)?;
    if mode != "stub" {
        return Err(failure(
            format!(
                "resolved mode {mode:?} does not establish system stub DNS use; resolver integration is unqualified"
            ),
            DnsState::Untouched,
        ));
    }
    let addresses = manager.dns().await.map_err(untouched)?;
    let domains = manager
        .domains()
        .await
        .map_err(untouched)?
        .into_iter()
        .map(|(ifindex, domain, route_only)| DomainRoute {
            ifindex,
            domain,
            route_only,
        })
        .collect::<Vec<_>>();
    let assessment = assess_domains(
        policy,
        link.index,
        &addresses.iter().map(|row| row.0).collect::<Vec<_>>(),
        &domains,
    );
    if !assessment.conflicts.is_empty() {
        return Err(DnsFailure {
            reason: "Existing matching DNS domains conflict with the selected VPN DNS policy"
                .into(),
            assessment: Some(assessment),
            state: DnsState::Untouched,
        });
    }
    let path = manager.get_link(link.index).await.map_err(untouched)?;
    let own = link_proxy(connection, owner, path)
        .await
        .map_err(untouched)?;
    let mut values = link_values(&own).await.map_err(untouched)?;
    if !values.dns.is_empty() || !values.domains.is_empty() {
        return Err(failure(
            "Owned TUN already has DNS configuration; preserve that owner",
            DnsState::Untouched,
        ));
    }
    link.check(true)
        .map_err(|e| failure(e, DnsState::Untouched))?;
    if current_owner(connection).await.map_err(untouched)? != owner {
        return Err(failure(
            "Resolver owner changed before configuration",
            DnsState::Untouched,
        ));
    }
    let wire_dns = wire_dns(&dns);
    *expected = Some(values.clone());
    // Pin the explicit default-route value first: otherwise adding a routing domain can change
    // resolved's inferred DefaultRoute value between partially completed writes.
    manager
        .set_link_default_route(link.index, true)
        .await
        .map_err(write_failure)?;
    values.default_route = true;
    *expected = Some(values.clone());
    link.check(true)
        .map_err(|e| failure(e, DnsState::CleanupRequired))?;
    manager
        .set_link_dns(link.index, wire_dns.clone())
        .await
        .map_err(write_failure)?;
    values.dns = wire_dns.clone();
    *expected = Some(values.clone());
    link.check(true)
        .map_err(|e| failure(e, DnsState::CleanupRequired))?;
    manager
        .set_link_domains(link.index, vec![(".".into(), true)])
        .await
        .map_err(write_failure)?;
    values.domains = vec![(".".into(), true)];
    *expected = Some(values.clone());
    let dirty = |e: zbus::Error| failure(e.to_string(), DnsState::CleanupRequired);
    if link_values(&own).await.map_err(dirty)? != values {
        return Err(failure(
            "Owned-link DNS readback differs from the selected configuration",
            DnsState::CleanupRequired,
        ));
    }
    link.check(true)
        .map_err(|e| failure(e, DnsState::CleanupRequired))?;
    if current_owner(connection).await.map_err(dirty)? != owner {
        return Err(failure(
            "Resolver owner changed after configuration",
            DnsState::CleanupRequired,
        ));
    }
    let final_addresses = manager.dns().await.map_err(dirty)?;
    let final_domains = manager
        .domains()
        .await
        .map_err(dirty)?
        .into_iter()
        .map(|(ifindex, domain, route_only)| DomainRoute {
            ifindex,
            domain,
            route_only,
        })
        .collect::<Vec<_>>();
    let assessment = assess_domains(
        policy,
        link.index,
        &final_addresses.iter().map(|row| row.0).collect::<Vec<_>>(),
        &final_domains,
    );
    if !assessment.conflicts.is_empty() {
        return Err(DnsFailure {
            reason: "DNS domain ownership changed during configuration".into(),
            assessment: Some(assessment),
            state: DnsState::CleanupRequired,
        });
    }
    Ok(DnsReceipt {
        resolver_owner: owner.into(),
        interface_index: link.index,
        interface_name: link.name.clone(),
        assessment,
        reverted: false,
    })
}
async fn revert(
    link: OwnedLink,
    connection: Connection,
    owner: String,
    policy: DnsPolicy,
    expected: Option<LinkValues>,
    mut revert_acknowledged: bool,
) -> OperationOutput {
    let result = async {
        let dirty = |e: zbus::Error| failure(e.to_string(), DnsState::CleanupRequired);
        link.check(false).map_err(|e| failure(e, DnsState::CleanupRequired))?;
        if current_owner(&connection).await.map_err(dirty)? != owner { return Err(failure("Original resolver owner is gone; cleanup needs explicit reconciliation", DnsState::CleanupRequired)); }
        let manager = manager(&connection, &owner).await.map_err(dirty)?;
        let path = manager.get_link(link.index).await.map_err(dirty)?;
        let own = link_proxy(&connection, &owner, path).await.map_err(dirty)?;
        if !revert_acknowledged {
            let observed = link_values(&own).await.map_err(dirty)?;
            if expected.as_ref() != Some(&observed) {
                return Err(failure("Owned-link DNS changed after our last acknowledged write; preserve the new settings", DnsState::CleanupRequired));
            }
            link.check(false).map_err(|e| failure(e, DnsState::CleanupRequired))?;
            manager.revert_link(link.index).await.map_err(write_failure)?;
            revert_acknowledged = true;
        }
        // A readback failure after the acknowledged Revert may be retried as observation only.
        link.check(false).map_err(|e| failure(e, DnsState::CleanupRequired))?;
        if !own.dns().await.map_err(dirty)?.is_empty() || !own.domains().await.map_err(dirty)?.is_empty() {
            return Err(failure("Owned-link DNS cleanup readback is not empty", DnsState::CleanupRequired));
        }
        if current_owner(&connection).await.map_err(dirty)? != owner { return Err(failure("Resolver owner changed during cleanup", DnsState::CleanupRequired)); }
        Ok(DnsReceipt { resolver_owner: owner.clone(), interface_index: link.index, interface_name: link.name.clone(), assessment: DnsAssessment { policy, retained_domains: vec![], conflicts: vec![] }, reverted: true })
    }.await;
    OperationOutput {
        connection: Some(connection),
        resolver_owner: Some(owner),
        expected,
        revert_acknowledged,
        result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dual_stack_dns_preserves_family_bytes_order_and_rejects_ambiguous_servers() {
        let dns: Vec<IpAddr> = vec![
            "2606:4700:4700::1111".parse().unwrap(),
            "1.1.1.1".parse().unwrap(),
        ];
        assert!(valid_dns(&dns));
        let expected = vec![
            (
                AF_INET6,
                vec![
                    0x26, 0x06, 0x47, 0x00, 0x47, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0x11, 0x11,
                ],
            ),
            (AF_INET, vec![1, 1, 1, 1]),
        ];
        assert_eq!(wire_dns(&dns), expected);
        for denied in [
            "::",
            "::1",
            "fe80::1",
            "ff02::1",
            "::ffff:1.1.1.1",
            "169.254.1.1",
        ] {
            assert!(!valid_dns(&[denied.parse().unwrap()]));
        }
        assert!(!valid_dns(&[dns[0], dns[0]]));
        let mut retained = LinkValues {
            dns: wire_dns(&dns),
            domains: vec![(".".into(), true)],
            default_route: true,
        };
        let exact = retained.clone();
        retained.dns.reverse();
        assert_ne!(retained, exact);
        retained = exact.clone();
        retained.dns[0].0 = AF_INET;
        assert_ne!(retained, exact);
    }

    fn route(index: i32, domain: &str, route_only: bool) -> DomainRoute {
        DomainRoute {
            ifindex: index,
            domain: domain.into(),
            route_only,
        }
    }
    #[test]
    fn exit_only_identifies_concrete_domains_without_rejecting_unmatched_dns() {
        let result = assess_domains(
            DnsPolicy::ExitOnly,
            9,
            &[0, 2, 3],
            &[
                route(2, "corp.example", false),
                route(8, "inactive.example", true),
                route(9, ".", true),
            ],
        );
        assert_eq!(result.conflicts, vec![route(2, "corp.example", false)]);
        assert!(
            assess_domains(DnsPolicy::ExitOnly, 9, &[0, 2], &[])
                .conflicts
                .is_empty()
        );
    }
    #[test]
    fn split_preserves_specific_search_and_routing_domains_but_rejects_root() {
        let domains = vec![
            route(2, "corp.example", false),
            route(3, "lab.example", true),
            route(0, ".", true),
        ];
        let result = assess_domains(DnsPolicy::PreserveSplitDomains, 9, &[0, 2, 3], &domains);
        assert_eq!(result.retained_domains, domains[..2]);
        assert_eq!(result.conflicts, vec![domains[2].clone()]);
    }
}
