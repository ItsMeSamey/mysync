//! Read-only systemd-resolved discovery for independently protected Provider DNS.
//! No live system bus operation is performed by merely importing this module.
#![forbid(unsafe_code)]

use super::dns_policy::{
    DnsRoutingPolicy, DnsScope, LinkIdentity, MAX_DOMAINS, MAX_SCOPES, MAX_SERVERS, RoutingDomain,
    normalize_domain,
};
use futures_util::{FutureExt, StreamExt};
use std::{
    collections::BTreeMap,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::watch,
    task::JoinHandle,
    time::{Instant, timeout},
};
use zbus::{
    Connection, Proxy,
    proxy::{Builder, CacheProperties, SignalStream},
    zvariant::OwnedObjectPath,
};

const SERVICE: &str = "org.freedesktop.resolve1";
const MANAGER: &str = "/org/freedesktop/resolve1";
const MANAGER_IFACE: &str = "org.freedesktop.resolve1.Manager";
const LINK_IFACE: &str = "org.freedesktop.resolve1.Link";
const REFRESH: Duration = Duration::from_millis(500);
const READ_LIMIT: Duration = Duration::from_secs(3);
const FRESH_FOR: Duration = Duration::from_secs(4);
const MAX_OWNED: usize = 32;
type Dns = (i32, i32, Vec<u8>);
type DnsEx = (i32, i32, Vec<u8>, u16, String);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DnsPrerequisite {
    SystemBusUnavailable,
    ResolvedUnavailable,
    PolicyReadUnavailable,
    PolicyChanging,
    NoConfiguredUpstream,
    UnsupportedPolicy,
    PolicyBounds,
    LinkChanged,
    MonitorStopped,
}
impl std::fmt::Display for DnsPrerequisite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::SystemBusUnavailable => "The ordinary system bus is unavailable",
            Self::ResolvedUnavailable => "systemd-resolved is unavailable",
            Self::PolicyReadUnavailable => "The OS DNS policy cannot be read completely",
            Self::PolicyChanging => "The OS DNS policy changed during observation",
            Self::NoConfiguredUpstream => "No usable OS underlay DNS upstream is configured",
            Self::UnsupportedPolicy => "The OS DNS policy requires a scoped or secure DNS service",
            Self::PolicyBounds => "The OS DNS policy exceeds supported bounds",
            Self::LinkChanged => "An original DNS or owned VPN link changed",
            Self::MonitorStopped => "The retained OS DNS monitor is stopped",
        })
    }
}
impl std::error::Error for DnsPrerequisite {}

type DiscoveryResult<T> = std::result::Result<T, DnsPrerequisite>;

struct Generation {
    policy: DnsRoutingPolicy,
    connection: Connection,
    revoked: watch::Sender<bool>,
}
struct Exclusion {
    token: u64,
    link: LinkIdentity,
}
struct State {
    current: Option<Arc<Generation>>,
    connection: Option<Connection>,
    last_raw: Option<DnsRoutingPolicy>,
    observed: Instant,
    unavailable: DnsPrerequisite,
    exclusions: BTreeMap<u32, Exclusion>,
    next_token: u64,
    exclusion_revision: u64,
    stopping: bool,
    revision: u64,
}
impl State {
    fn bump_revision(&mut self) -> bool {
        if let Some(next) = self.revision.checked_add(1) {
            self.revision = next;
            true
        } else {
            self.stopping = true;
            self.unavailable = DnsPrerequisite::MonitorStopped;
            false
        }
    }
    fn invalidate(&mut self, reason: DnsPrerequisite) {
        let changed = self.current.is_some() || self.unavailable != reason;
        if let Some(generation) = self.current.take() {
            generation.revoked.send_replace(true);
        }
        self.unavailable = reason;
        if changed {
            self.bump_revision();
        }
    }
    fn expire(&mut self) {
        if self.current.is_some() && self.observed.elapsed() > FRESH_FOR {
            self.invalidate(DnsPrerequisite::PolicyReadUnavailable);
        }
    }
}
struct Core {
    state: Mutex<State>,
}

/// Retain this owner in the concrete factory and join it after actor cleanup,
/// before closing main IPC. Initial Unavailable is a state, not Provider failure.
#[must_use = "retain the monitor handle and call shutdown after all actor cleanup"]
pub struct UnderlayDnsDiscovery {
    core: Arc<Core>,
    stop: watch::Sender<bool>,
    monitor: Option<JoinHandle<io::Result<()>>>,
    joined: Option<std::result::Result<(), io::ErrorKind>>,
}

#[derive(Clone)]
pub struct DnsPolicyLease {
    generation: Arc<Generation>,
    core: Arc<Core>,
}

/// Authenticated Driver owns this token until real DNS/link closure is observed.
/// Drop does not remove the exclusion or manufacture a cleanup receipt.
#[must_use = "retain until release_after_dns_closed returns true"]
pub struct OwnedLinkRegistration {
    lease: DnsPolicyLease,
    token: u64,
    link: LinkIdentity,
    released: bool,
}

struct Session {
    connection: Connection,
    dbus: Proxy<'static>,
    changed: SignalStream<'static>,
}

impl UnderlayDnsDiscovery {
    pub async fn connect() -> Self {
        let core = Arc::new(Core {
            state: Mutex::new(State {
                current: None,
                connection: None,
                last_raw: None,
                observed: Instant::now(),
                unavailable: DnsPrerequisite::ResolvedUnavailable,
                exclusions: BTreeMap::new(),
                next_token: 1,
                exclusion_revision: 0,
                stopping: false,
                revision: 0,
            }),
        });
        // No task is spawned until all constructor awaits have completed. Canceling
        // construction therefore cannot detach an application-owned monitor.
        let initial = timeout(READ_LIMIT, async {
            let mut session = open_session().await?;
            let policy = stable_read(&session).await?;
            if owner_change_pending(&mut session) {
                return Err(DnsPrerequisite::PolicyChanging);
            }
            Ok::<_, DnsPrerequisite>((session, policy))
        })
        .await;
        let session = match initial {
            Ok(Ok((session, policy))) => {
                core.publish(policy, session.connection.clone());
                Some(session)
            }
            Ok(Err(error)) => {
                core.invalidate(error);
                None
            }
            Err(_) => {
                core.invalidate(DnsPrerequisite::PolicyReadUnavailable);
                None
            }
        };
        let (stop, stopped) = watch::channel(false);
        let worker_core = core.clone();
        let monitor = tokio::spawn(async move { monitor(worker_core, stopped, session).await });
        Self {
            core,
            stop,
            monitor: Some(monitor),
            joined: None,
        }
    }

    pub fn snapshot(&self) -> DiscoveryResult<DnsPolicyLease> {
        if self.monitor.as_ref().is_none_or(|task| task.is_finished()) {
            self.core.invalidate(DnsPrerequisite::MonitorStopped);
        }
        let mut state = self
            .core
            .state
            .lock()
            .map_err(|_| DnsPrerequisite::MonitorStopped)?;
        state.expire();
        if state.stopping || self.monitor.as_ref().is_none_or(|task| task.is_finished()) {
            return Err(DnsPrerequisite::MonitorStopped);
        }
        let generation = state.current.as_ref().ok_or(state.unavailable)?;
        if state.observed.elapsed() > FRESH_FOR || *generation.revoked.borrow() {
            return Err(DnsPrerequisite::PolicyReadUnavailable);
        }
        Ok(DnsPolicyLease {
            generation: generation.clone(),
            core: self.core.clone(),
        })
    }

    /// Cached projection for authenticated SDK status; performs no bus access,
    /// creates no monitor and never substitutes public/stub DNS addresses.
    pub fn service_status(&self) -> (u64, DiscoveryResult<Vec<Ipv4Addr>>) {
        if self.monitor.as_ref().is_none_or(|task| task.is_finished()) {
            self.core.invalidate(DnsPrerequisite::MonitorStopped);
        }
        let Ok(mut state) = self.core.state.lock() else {
            return (0, Err(DnsPrerequisite::MonitorStopped));
        };
        state.expire();
        let result = if state.stopping {
            Err(DnsPrerequisite::MonitorStopped)
        } else if let Some(generation) = &state.current {
            generation.policy.host_ipv4_servers().map_err(|error| {
                if error.kind() == io::ErrorKind::Unsupported {
                    DnsPrerequisite::UnsupportedPolicy
                } else {
                    DnsPrerequisite::NoConfiguredUpstream
                }
            })
        } else {
            Err(state.unavailable)
        };
        (state.revision, result)
    }

    pub async fn shutdown(&mut self) -> io::Result<bool> {
        {
            let mut state = self
                .core
                .state
                .lock()
                .map_err(|_| unavailable("DNS monitor lock failed"))?;
            if !state.exclusions.is_empty() {
                return Ok(false);
            }
            state.stopping = true;
        }
        self.core.invalidate(DnsPrerequisite::MonitorStopped);
        self.stop.send_replace(true);
        if self.joined.is_none() {
            if let Some(task) = &mut self.monitor {
                // Await by reference: outer cancellation retains this exact handle.
                let result = task.await;
                self.joined = Some(match result {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(error)) => Err(error.kind()),
                    Err(_) => Err(io::ErrorKind::Other),
                });
                self.monitor.take();
            } else {
                return Err(unavailable("DNS monitor join owner is absent"));
            }
        }
        match self.joined {
            Some(Ok(())) => Ok(true),
            _ => Err(unavailable("DNS discovery monitor did not join normally")),
        }
    }
}

impl DnsPolicyLease {
    pub fn policy(&self) -> &DnsRoutingPolicy {
        &self.generation.policy
    }
    pub fn revoked(&self) -> watch::Receiver<bool> {
        self.generation.revoked.subscribe()
    }
    pub fn is_current(&self) -> bool {
        let Ok(state) = self.core.state.lock() else {
            return false;
        };
        self.current_locked(&state)
    }
    fn current_locked(&self, state: &State) -> bool {
        !state.stopping
            && state.observed.elapsed() <= FRESH_FOR
            && !*self.generation.revoked.borrow()
            && state
                .current
                .as_ref()
                .is_some_and(|value| Arc::ptr_eq(value, &self.generation))
    }

    /// Driver must authenticate the full original helper binding/policy/epoch
    /// before calling this. This method independently proves the offered real
    /// kernel link and empty pre-configuration DNS state before enabling its ACK.
    pub async fn register_owned_link(
        &self,
        ifindex: u32,
        name: &str,
    ) -> io::Result<OwnedLinkRegistration> {
        if !self.is_current() {
            return Err(unavailable("Original DNS policy lease was revoked"));
        }
        let link = LinkIdentity::read(ifindex, name)?;
        let connection = &self.generation.connection;
        let expected_owner = &self.generation.policy.resolver_owner;
        timeout(
            READ_LIMIT,
            verify_empty_link(connection, expected_owner, &link),
        )
        .await
        .map_err(|_| unavailable("Owned link DNS observation timed out"))??;
        link.check()?;
        let mut state = self
            .core
            .state
            .lock()
            .map_err(|_| unavailable("DNS monitor lock failed"))?;
        if !self.current_locked(&state)
            || state.exclusions.contains_key(&ifindex)
            || state.exclusions.len() >= MAX_OWNED
        {
            return Err(unavailable(
                "Original DNS lease or owned-link registration changed",
            ));
        }
        if state.last_raw.as_ref().is_some_and(|policy| {
            policy
                .scopes
                .iter()
                .any(|scope| scope.ifindex() == ifindex && !scope.servers.is_empty())
        }) {
            return Err(unavailable("Offered link already contributes DNS policy"));
        }
        let token = state.next_token;
        state.next_token = token
            .checked_add(1)
            .ok_or_else(|| unavailable("Owned link token exhausted"))?;
        state.exclusions.insert(
            ifindex,
            Exclusion {
                token,
                link: link.clone(),
            },
        );
        state.exclusion_revision = state.exclusion_revision.wrapping_add(1);
        Ok(OwnedLinkRegistration {
            lease: self.clone(),
            token,
            link,
            released: false,
        })
    }
}

impl OwnedLinkRegistration {
    pub fn is_current(&self) -> bool {
        if self.released || self.link.check().is_err() {
            return false;
        }
        let Ok(state) = self.lease.core.state.lock() else {
            return false;
        };
        self.lease.current_locked(&state)
            && state
                .exclusions
                .get(&self.link.ifindex)
                .is_some_and(|entry| entry.token == self.token && entry.link == self.link)
    }

    /// No caller boolean is accepted. A still-existing original TUN may be released
    /// after actual DNS/Domain removal, before its final packet/helper lifetime ends.
    /// A replacement resolved owner is observed ONLY for this read-only cleanup;
    /// it cannot revive the original resolver lease or authorize a new query.
    pub async fn release_after_dns_closed(&mut self) -> io::Result<bool> {
        if self.released {
            return Ok(true);
        }
        match self.link.check() {
            Ok(()) => {
                let connection = {
                    let state = self
                        .lease
                        .core
                        .state
                        .lock()
                        .map_err(|_| unavailable("DNS monitor lock failed"))?;
                    state
                        .connection
                        .clone()
                        .unwrap_or_else(|| self.lease.generation.connection.clone())
                };
                let owner = timeout(READ_LIMIT, current_owner(&connection))
                    .await
                    .map_err(|_| unavailable("DNS cleanup owner observation timed out"))?
                    .map_err(|_| unavailable("DNS cleanup owner is unavailable"))?;
                if timeout(
                    READ_LIMIT,
                    verify_empty_link(&connection, &owner, &self.link),
                )
                .await
                .map_err(|_| unavailable("DNS cleanup observation timed out"))?
                .is_err()
                {
                    return Ok(false);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => {
                // A different directory at the same name/index proves the pinned
                // original sysfs inode is gone; permission/I/O errors do not.
                let current = LinkIdentity::read(self.link.ifindex, &self.link.name);
                if !matches!(current, Ok(ref value) if value != &self.link) {
                    return Ok(false);
                }
            }
        }
        let mut state = self
            .lease
            .core
            .state
            .lock()
            .map_err(|_| unavailable("DNS monitor lock failed"))?;
        if !state
            .exclusions
            .get(&self.link.ifindex)
            .is_some_and(|entry| entry.token == self.token && entry.link == self.link)
        {
            return Err(unavailable("Original owned-link exclusion token is absent"));
        }
        state.exclusions.remove(&self.link.ifindex);
        state.exclusion_revision = state.exclusion_revision.wrapping_add(1);
        self.released = true;
        Ok(true)
    }
}
impl Drop for OwnedLinkRegistration {
    fn drop(&mut self) {
        if !self.released
            && let Ok(mut state) = self.lease.core.state.lock()
        {
            // Losing the only cleanup token is not a recoverable DNS refresh.
            // Keep its exclusion debt and prevent a later poll reopening admission.
            state.stopping = true;
            state.invalidate(DnsPrerequisite::MonitorStopped);
        }
    }
}

impl Core {
    fn observe_connection(&self, connection: Connection) {
        if let Ok(mut state) = self.state.lock() {
            state.connection = Some(connection);
        }
    }
    fn exclusions(&self) -> io::Result<(u64, Vec<LinkIdentity>)> {
        let state = self
            .state
            .lock()
            .map_err(|_| unavailable("DNS monitor lock failed"))?;
        Ok((
            state.exclusion_revision,
            state
                .exclusions
                .values()
                .map(|value| value.link.clone())
                .collect(),
        ))
    }
    fn invalidate(&self, reason: DnsPrerequisite) {
        if let Ok(mut state) = self.state.lock() {
            state.invalidate(reason);
        }
    }
    fn publish(&self, raw: DnsRoutingPolicy, connection: Connection) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.stopping {
            return;
        }
        state.connection = Some(connection.clone());
        let mut policy = raw.clone();
        let exclusions: Vec<_> = state
            .exclusions
            .values()
            .map(|entry| entry.link.clone())
            .collect();
        for exclusion in exclusions {
            if exclusion.check().is_err() {
                state.invalidate(DnsPrerequisite::LinkChanged);
                return;
            }
            if policy.scopes.iter().any(|scope| {
                scope.ifindex() == exclusion.ifindex && scope.link.as_ref() != Some(&exclusion)
            }) {
                state.invalidate(DnsPrerequisite::LinkChanged);
                return;
            }
            policy
                .scopes
                .retain(|scope| scope.ifindex() != exclusion.ifindex);
        }
        state.last_raw = Some(raw);
        if policy.validate().is_err() {
            state.invalidate(DnsPrerequisite::NoConfiguredUpstream);
            return;
        }
        if state
            .current
            .as_ref()
            .is_some_and(|old| old.policy == policy)
        {
            state.observed = Instant::now();
            return;
        }
        if let Some(old) = state.current.take() {
            old.revoked.send_replace(true);
        }
        if !state.bump_revision() {
            return;
        }
        let (revoked, _) = watch::channel(false);
        state.current = Some(Arc::new(Generation {
            policy,
            connection,
            revoked,
        }));
        state.observed = Instant::now();
    }
}

struct MonitorExit(Arc<Core>);
impl Drop for MonitorExit {
    fn drop(&mut self) {
        self.0.invalidate(DnsPrerequisite::MonitorStopped);
    }
}
async fn monitor(
    core: Arc<Core>,
    mut stopped: watch::Receiver<bool>,
    mut session: Option<Session>,
) -> io::Result<()> {
    let _exit = MonitorExit(core.clone());
    loop {
        if *stopped.borrow() || stopped.has_changed().is_err() {
            break;
        }
        if session.is_none() {
            let opened = tokio::select! {
                biased;
                _ = stopped.changed() => break,
                result = timeout(READ_LIMIT, open_session()) => result,
            };
            match opened {
                Ok(Ok(value)) => {
                    core.observe_connection(value.connection.clone());
                    session = Some(value);
                }
                Ok(Err(error)) => {
                    core.invalidate(error);
                }
                Err(_) => {
                    core.invalidate(DnsPrerequisite::SystemBusUnavailable);
                }
            }
        }
        if let Some(active) = session.as_mut() {
            let (revision, excluded) = core.exclusions()?;
            let (owner_event, result) = tokio::select! {
                biased;
                _ = stopped.changed() => break,
                _ = active.changed.next() => (true, Err(DnsPrerequisite::PolicyChanging)),
                value = timeout(READ_LIMIT, stable_read_parts(&active.connection, &active.dbus, &excluded)) =>
                    (false, value.unwrap_or(Err(DnsPrerequisite::PolicyReadUnavailable))),
            };
            // An authenticated registration can race a read started before its
            // ACK. Retry that read with the new exclusion set instead of treating
            // our own later SetLinkDNS as a foreign underlay policy change.
            if owner_event || core.exclusions()?.0 == revision {
                match result {
                    Ok(policy) => core.publish(policy, active.connection.clone()),
                    Err(error) => core.invalidate(error),
                }
            }
            if active.connection.is_closed() {
                let old = session.take().expect("original bus session");
                let _ = old.connection.close().await;
            }
        }
        tokio::select! {
            biased;
            _ = stopped.changed() => break,
            _ = tokio::time::sleep(REFRESH) => {},
        }
    }
    core.invalidate(DnsPrerequisite::MonitorStopped);
    if let Some(session) = session {
        session.connection.close().await.map_err(io_error)?;
    }
    Ok(())
}

async fn proxy(
    connection: &Connection,
    owner: String,
    path: String,
    interface: &'static str,
) -> zbus::Result<Proxy<'static>> {
    Builder::<Proxy<'static>>::new(connection)
        .destination(owner)?
        .path(path)?
        .interface(interface)?
        .cache_properties(CacheProperties::No)
        .build()
        .await
}
async fn bus_proxy(connection: &Connection) -> zbus::Result<Proxy<'static>> {
    proxy(
        connection,
        "org.freedesktop.DBus".into(),
        "/org/freedesktop/DBus".into(),
        "org.freedesktop.DBus",
    )
    .await
}
async fn open_session() -> DiscoveryResult<Session> {
    let connection = Connection::system()
        .await
        .map_err(|_| DnsPrerequisite::SystemBusUnavailable)?;
    let dbus = bus_proxy(&connection)
        .await
        .map_err(|_| DnsPrerequisite::SystemBusUnavailable)?;
    let changed = dbus
        .receive_signal_with_args("NameOwnerChanged", &[(0, SERVICE)])
        .await
        .map_err(|_| DnsPrerequisite::SystemBusUnavailable)?;
    Ok(Session {
        connection,
        dbus,
        changed,
    })
}
fn owner_change_pending(session: &mut Session) -> bool {
    session.changed.next().now_or_never().is_some()
}
async fn current_owner(connection: &Connection) -> DiscoveryResult<String> {
    let dbus = bus_proxy(connection)
        .await
        .map_err(|_| DnsPrerequisite::SystemBusUnavailable)?;
    owner_from(&dbus).await
}
async fn owner_from(dbus: &Proxy<'_>) -> DiscoveryResult<String> {
    let owner: String = dbus
        .call("GetNameOwner", &(SERVICE,))
        .await
        .map_err(|_| DnsPrerequisite::ResolvedUnavailable)?;
    if !owner.starts_with(':') {
        return Err(DnsPrerequisite::ResolvedUnavailable);
    }
    Ok(owner)
}
async fn stable_read(session: &Session) -> DiscoveryResult<DnsRoutingPolicy> {
    stable_read_parts(&session.connection, &session.dbus, &[]).await
}
async fn stable_read_parts(
    connection: &Connection,
    dbus: &Proxy<'_>,
    excluded: &[LinkIdentity],
) -> DiscoveryResult<DnsRoutingPolicy> {
    let owner = owner_from(dbus).await?;
    let first = read_policy(connection, &owner, excluded).await?;
    let second = read_policy(connection, &owner, excluded).await?;
    if first != second || owner_from(dbus).await? != owner {
        return Err(DnsPrerequisite::PolicyChanging);
    }
    Ok(second)
}

async fn read_policy(
    connection: &Connection,
    owner: &str,
    excluded: &[LinkIdentity],
) -> DiscoveryResult<DnsRoutingPolicy> {
    let manager = proxy(connection, owner.into(), MANAGER.into(), MANAGER_IFACE)
        .await
        .map_err(read_error)?;
    let mut dns: Vec<Dns> = manager.get_property("DNS").await.map_err(read_error)?;
    let mut dns_ex: Vec<DnsEx> = manager.get_property("DNSEx").await.map_err(read_error)?;
    let mut domains: Vec<(i32, String, bool)> =
        manager.get_property("Domains").await.map_err(read_error)?;
    let tls: String = manager
        .get_property("DNSOverTLS")
        .await
        .map_err(read_error)?;
    let dnssec: String = manager.get_property("DNSSEC").await.map_err(read_error)?;
    if dns.len() > MAX_SERVERS || dns_ex.len() > MAX_SERVERS || domains.len() > MAX_DOMAINS {
        return Err(DnsPrerequisite::PolicyBounds);
    }
    for link in excluded {
        link.check().map_err(|_| DnsPrerequisite::LinkChanged)?;
        dns.retain(|record| record.0 != link.ifindex as i32);
        dns_ex.retain(|record| record.0 != link.ifindex as i32);
        domains.retain(|record| record.0 != link.ifindex as i32);
    }
    check_dns_consistency(&dns, &dns_ex)?;
    let mut groups: BTreeMap<i32, Vec<DnsEx>> = BTreeMap::new();
    for record in dns_ex {
        if record.0 < 0 {
            return Err(DnsPrerequisite::PolicyReadUnavailable);
        }
        groups.entry(record.0).or_default().push(record);
    }
    if groups.len() > MAX_SCOPES {
        return Err(DnsPrerequisite::PolicyBounds);
    }
    let mut scopes = Vec::new();
    for (index, records) in groups {
        let expected_domains: Vec<_> = domains
            .iter()
            .filter(|record| record.0 == index)
            .map(|record| (record.1.clone(), record.2))
            .collect();
        let (link, object_path, default_route, link_domains, link_tls, link_dnssec) = if index == 0
        {
            (
                None,
                None,
                true,
                expected_domains,
                tls.clone(),
                dnssec.clone(),
            )
        } else {
            let path: OwnedObjectPath = manager
                .call("GetLink", &(index,))
                .await
                .map_err(read_error)?;
            let proxy = proxy(connection, owner.into(), path.to_string(), LINK_IFACE)
                .await
                .map_err(read_error)?;
            let link_dns: Vec<(i32, Vec<u8>)> =
                proxy.get_property("DNS").await.map_err(read_error)?;
            let link_ex: Vec<(i32, Vec<u8>, u16, String)> =
                proxy.get_property("DNSEx").await.map_err(read_error)?;
            let link_domains: Vec<(String, bool)> =
                proxy.get_property("Domains").await.map_err(read_error)?;
            let default: bool = proxy
                .get_property("DefaultRoute")
                .await
                .map_err(read_error)?;
            let link_tls: String = proxy.get_property("DNSOverTLS").await.map_err(read_error)?;
            let link_dnssec: String = proxy.get_property("DNSSEC").await.map_err(read_error)?;
            let expanded: Vec<DnsEx> = link_ex
                .into_iter()
                .map(|(family, bytes, port, name)| (index, family, bytes, port, name))
                .collect();
            let plain: Vec<Dns> = link_dns
                .into_iter()
                .map(|(family, bytes)| (index, family, bytes))
                .collect();
            check_dns_consistency(&plain, &expanded)?;
            if expanded != records || link_domains != expected_domains {
                return Err(DnsPrerequisite::PolicyChanging);
            }
            let identity =
                LinkIdentity::find(index as u32).map_err(|_| DnsPrerequisite::LinkChanged)?;
            (
                Some(identity),
                Some(path.to_string()),
                default,
                link_domains,
                inherit(link_tls, &tls),
                inherit(link_dnssec, &dnssec),
            )
        };
        let mut servers = Vec::new();
        let mut server_names = Vec::new();
        for (_, family, bytes, port, server_name) in &records {
            if server_name.len() > 253 {
                return Err(DnsPrerequisite::PolicyBounds);
            }
            let address = decode_address(index as u32, *family, bytes, *port)?;
            // Never protect a loopback stub socket: its upstream traffic belongs
            // to another process and would not be covered by our socket marks.
            if address.ip().is_loopback() {
                continue;
            }
            if !servers.contains(&address) {
                servers.push(address);
                server_names.push(server_name.clone());
            }
        }
        let domains = link_domains
            .into_iter()
            .map(|(name, route_only)| {
                Ok(RoutingDomain {
                    suffix: normalize_domain(&name)
                        .map_err(|_| DnsPrerequisite::PolicyReadUnavailable)?,
                    route_only,
                })
            })
            .collect::<DiscoveryResult<Vec<_>>>()?;
        scopes.push(DnsScope {
            link,
            object_path,
            servers,
            server_names,
            domains,
            default_route,
            dns_over_tls: link_tls,
            dnssec: link_dnssec,
        });
    }
    Ok(DnsRoutingPolicy {
        resolver_owner: owner.into(),
        scopes,
    })
}

async fn verify_empty_link(
    connection: &Connection,
    owner: &str,
    link: &LinkIdentity,
) -> io::Result<()> {
    if current_owner(connection).await.map_err(io_error)? != owner {
        return Err(unavailable(
            "Resolved owner changed during owned-link observation",
        ));
    }
    link.check()?;
    let manager = proxy(connection, owner.into(), MANAGER.into(), MANAGER_IFACE)
        .await
        .map_err(io_error)?;
    let dns: Vec<Dns> = manager.get_property("DNS").await.map_err(io_error)?;
    let domains: Vec<(i32, String, bool)> =
        manager.get_property("Domains").await.map_err(io_error)?;
    if dns.len() > MAX_SERVERS
        || domains.len() > MAX_DOMAINS
        || dns.iter().any(|value| value.0 == link.ifindex as i32)
        || domains.iter().any(|value| value.0 == link.ifindex as i32)
    {
        return Err(unavailable("Original owned link still has DNS policy"));
    }
    let path: OwnedObjectPath = manager
        .call("GetLink", &(link.ifindex as i32,))
        .await
        .map_err(io_error)?;
    let link_proxy = proxy(connection, owner.into(), path.to_string(), LINK_IFACE)
        .await
        .map_err(io_error)?;
    let dns: Vec<(i32, Vec<u8>)> = link_proxy.get_property("DNS").await.map_err(io_error)?;
    let domains: Vec<(String, bool)> =
        link_proxy.get_property("Domains").await.map_err(io_error)?;
    if !dns.is_empty() || !domains.is_empty() {
        return Err(unavailable("Original owned Link DNS policy is not empty"));
    }
    link.check()?;
    if current_owner(connection).await.map_err(io_error)? != owner {
        return Err(unavailable(
            "Resolved owner changed during owned-link observation",
        ));
    }
    Ok(())
}
fn check_dns_consistency(dns: &[Dns], extended: &[DnsEx]) -> DiscoveryResult<()> {
    if dns.len() > MAX_SERVERS || extended.len() > MAX_SERVERS {
        return Err(DnsPrerequisite::PolicyBounds);
    }
    let plain: Vec<Dns> = extended
        .iter()
        .map(|(index, family, bytes, _, _)| (*index, *family, bytes.clone()))
        .collect();
    if dns != plain {
        return Err(DnsPrerequisite::PolicyChanging);
    }
    Ok(())
}
fn decode_address(index: u32, family: i32, bytes: &[u8], port: u16) -> DiscoveryResult<SocketAddr> {
    let port = if port == 0 { 53 } else { port };
    let address = match (family, bytes.len()) {
        (2, 4) => SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3])),
            port,
        ),
        (10, 16) => {
            let mut octets = [0; 16];
            octets.copy_from_slice(bytes);
            let address = Ipv6Addr::from(octets);
            if address.is_unicast_link_local() && index == 0 {
                return Err(DnsPrerequisite::PolicyReadUnavailable);
            }
            SocketAddr::V6(SocketAddrV6::new(
                address,
                port,
                0,
                if address.is_unicast_link_local() {
                    index
                } else {
                    0
                },
            ))
        }
        _ => return Err(DnsPrerequisite::PolicyReadUnavailable),
    };
    if address.ip().is_unspecified() || address.ip().is_multicast() {
        return Err(DnsPrerequisite::PolicyReadUnavailable);
    }
    Ok(address)
}
fn inherit(value: String, global: &str) -> String {
    if value.is_empty() {
        global.into()
    } else {
        value
    }
}
fn read_error(_: zbus::Error) -> DnsPrerequisite {
    DnsPrerequisite::PolicyReadUnavailable
}
fn io_error(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}
fn unavailable(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, message)
}

#[allow(dead_code)]
fn send_sync_witness() {
    fn check<T: Send + Sync>() {}
    check::<DnsPolicyLease>();
    check::<OwnedLinkRegistration>();
    check::<UnderlayDnsDiscovery>();
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scoped_ipv6_and_loopback_are_distinguished() {
        let link_local = Ipv6Addr::from([0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        assert!(decode_address(0, 10, &link_local.octets(), 0).is_err());
        let SocketAddr::V6(address) = decode_address(7, 10, &link_local.octets(), 0).unwrap()
        else {
            panic!()
        };
        assert_eq!(address.scope_id(), 7);
        assert_eq!(address.port(), 53);
        assert!(
            decode_address(0, 2, &[127, 0, 0, 53], 0)
                .unwrap()
                .ip()
                .is_loopback()
        );
    }
    #[test]
    fn mismatched_manager_extended_policy_is_not_certified() {
        let dns = vec![(2, 2, vec![192, 0, 2, 1])];
        let extended = vec![(2, 2, vec![192, 0, 2, 2], 53, String::new())];
        assert_eq!(
            check_dns_consistency(&dns, &extended),
            Err(DnsPrerequisite::PolicyChanging)
        );
    }
}
