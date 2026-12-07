//! Private Provider bootstrap resolver. Requires hickory-proto =0.26.0 (std only).
//! Every socket belongs to this resolver and is protected before connect/send.
//! OS DNS policy is discovered separately; queries use only these protected sockets.
//! No OS resolver query, global DNS write, public default, or UDX gate reentry is used.
#![forbid(unsafe_code)]

use super::dns_policy::{DnsEndpoint, DnsRoutingPolicy};
use socket2::SockRef;

#[path = "dns_wire.rs"]
mod dns_wire;
#[cfg(test)]
use dns_wire::parse_answer;
use dns_wire::{
    Answer, MAX_ADDRESSES, MAX_ALIASES, MAX_MESSAGE, answer_with_tcp, hostname, make_query,
};
use hickory_proto::rr::{Name, RecordType};
#[cfg(test)]
use hickory_proto::{
    op::{Message, MessageType, OpCode, Query},
    rr::RData,
};
use std::{
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    os::fd::{AsFd, OwnedFd},
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpSocket, UdpSocket},
    sync::watch,
    task::JoinHandle,
};

pub type Work<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
const MAX_UDP: usize = 4096;
const EXCHANGE_TIMEOUT: Duration = Duration::from_secs(3);

/// Exclusively owned, disposable DNS sockets only. The duplicate refers to the
/// same kernel socket. The helper MUST retain the protection mark through final
/// socket destruction, including TCP retransmissions after the last FD closes.
/// Shared Provider transport protection/restoration cannot implement this contract.
/// This backend must not enter UDX admission/publication. Epoch is an identity,
/// not authorization; the Provider adapter pins its ordinary helper lease.
pub trait SocketProtector: Send + Sync {
    fn protect_dns_socket(&self, socket: OwnedFd, epoch: u64) -> Work<'static, ProtectionResult>;
}

/// A lost protection must signal true or close its revocation watch. Retirement
/// closes the helper's final duplicate WITHOUT restoring or clearing the mark.
/// It must not transfer a live descriptor to another owner. This also applies to
/// partial failures: a possibly changed mark stays until that socket is destroyed.
/// Retirement is cancellation-safe/idempotent: retries reconcile the same request,
/// and false/error retains its exact mutation owner. True is the final-close receipt.
pub trait Protection: Send + Sync {
    fn revoked(&self) -> watch::Receiver<bool>;
    fn retire(&mut self) -> Work<'_, io::Result<bool>>;
}

pub enum ProtectionResult {
    Ready(Box<dyn Protection>),
    Failed {
        error: io::Error,
        pending: Option<Box<dyn Protection>>,
    },
}

enum ProtectionState {
    Applying(Work<'static, ProtectionResult>),
    Ready {
        owner: Box<dyn Protection>,
        source: watch::Receiver<bool>,
    },
    Failed {
        kind: io::ErrorKind,
        message: String,
        pending: Option<Box<dyn Protection>>,
    },
    Released,
}

struct SocketOperation {
    // Retain the exact socket even when a connect or helper acknowledgement fails.
    socket: Option<OwnedFd>,
    state: ProtectionState,
    stop_monitor: watch::Sender<bool>,
    monitor: Option<JoinHandle<()>>,
}

struct MonitorLoss {
    revoked: watch::Sender<bool>,
    armed: bool,
}
impl Drop for MonitorLoss {
    fn drop(&mut self) {
        if self.armed {
            self.revoked.send_replace(true);
        }
    }
}

fn revocation_monitor(
    mut source: watch::Receiver<bool>,
    mut stopped: watch::Receiver<bool>,
    revoked: watch::Sender<bool>,
) -> impl Future<Output = ()> + Send + 'static {
    let loss = MonitorLoss {
        revoked,
        armed: true,
    };
    async move {
        // Move the entire guard into the future, even before its first poll.
        // Capturing only its Copy armed field would drop the guard at construction.
        let mut loss = loss;
        tokio::select! {
            biased;
            _ = wait_lost(&mut source) => {},
            _ = wait_lost(&mut stopped) => { loss.armed = false; },
        }
    }
}

impl SocketOperation {
    fn new(socket: &impl AsFd, protector: &dyn SocketProtector, epoch: u64) -> io::Result<Self> {
        let retained = socket.as_fd().try_clone_to_owned()?;
        let supplied = socket.as_fd().try_clone_to_owned()?;
        let (stop_monitor, _) = watch::channel(false);
        Ok(Self {
            socket: Some(retained),
            state: ProtectionState::Applying(protector.protect_dns_socket(supplied, epoch)),
            stop_monitor,
            monitor: None,
        })
    }

    async fn drive(&mut self, revoked: &watch::Sender<bool>) -> io::Result<()> {
        loop {
            match &mut self.state {
                ProtectionState::Applying(future) => {
                    // The future lives in self, not in the caller's cancellable stack.
                    let result = future.as_mut().await;
                    self.state = match result {
                        ProtectionResult::Ready(owner) => {
                            let source = owner.revoked();
                            ProtectionState::Ready { owner, source }
                        }
                        ProtectionResult::Failed { error, pending } => {
                            revoked.send_replace(true);
                            ProtectionState::Failed {
                                kind: error.kind(),
                                message: error.to_string(),
                                pending,
                            }
                        }
                    };
                }
                ProtectionState::Ready { source, .. } => {
                    if watch_lost(source) {
                        revoked.send_replace(true);
                        return Err(failure("DNS socket protection was revoked"));
                    }
                    if self.monitor.is_none() {
                        self.monitor = Some(tokio::spawn(revocation_monitor(
                            source.clone(),
                            self.stop_monitor.subscribe(),
                            revoked.clone(),
                        )));
                    }
                    return Ok(());
                }
                ProtectionState::Failed { kind, message, .. } => {
                    return Err(io::Error::new(*kind, message.clone()));
                }
                ProtectionState::Released => {
                    return Err(failure("DNS socket protection was released"));
                }
            }
        }
    }

    fn healthy(&self) -> bool {
        matches!(&self.state, ProtectionState::Ready { source, .. } if !watch_lost(source))
            && self
                .monitor
                .as_ref()
                .is_some_and(|handle| !handle.is_finished())
    }

    async fn retire(&mut self, revoked: &watch::Sender<bool>) -> io::Result<bool> {
        // All query I/O handles have already been retired by the caller. Drop
        // our last local duplicate before asking the helper for final close;
        // the helper's duplicate stays marked throughout any TCP retransmissions.
        self.socket.take();
        loop {
            let owner = match &mut self.state {
                // Even shutdown waits for the original helper operation. A failed
                // result may still supply the exact mutation owner to release.
                ProtectionState::Applying(_) => {
                    let _ = self.drive(revoked).await;
                    continue;
                }
                ProtectionState::Ready { owner, .. }
                | ProtectionState::Failed {
                    pending: Some(owner),
                    ..
                } => Some(owner),
                ProtectionState::Failed { pending: None, .. } | ProtectionState::Released => None,
            };
            self.stop_monitor.send_replace(true);
            if let Some(handle) = &mut self.monitor {
                let joined = handle.await;
                self.monitor = None;
                if joined.is_err() {
                    revoked.send_replace(true);
                    return Err(failure("DNS protection monitor did not join normally"));
                }
            }
            let released = match owner {
                Some(owner) => owner.retire().await?,
                None => true,
            };
            if released {
                self.state = ProtectionState::Released;
            }
            return Ok(released);
        }
    }
}

struct UdpEntry {
    address: SocketAddr,
    socket: Option<UdpSocket>,
    protection: SocketOperation,
    used_ids: [u64; 1024],
}

impl UdpEntry {
    fn next_id(&mut self) -> io::Result<u16> {
        let mut random = [0; 2];
        getrandom::fill(&mut random)
            .map_err(|_| failure("Cannot allocate DNS transaction identity"))?;
        let first = u16::from_ne_bytes(random);
        // Never reuse an ID on this retained UDP socket, including cancelled queries.
        // The bounded bitmap prevents a delayed identical response from matching a
        // later transaction. Exhaustion requires a new resolver lifetime/socket.
        for offset in 0..=u16::MAX {
            let id = first.wrapping_add(offset);
            let word = usize::from(id) / 64;
            let mask = 1_u64 << (id % 64);
            if self.used_ids[word] & mask == 0 {
                self.used_ids[word] |= mask;
                return Ok(id);
            }
        }
        Err(failure(
            "DNS transaction identities exhausted for this socket",
        ))
    }
}

/// The shared lifetime adapter keeps this handle outside its serial resolver lock,
/// so shutdown can close admission and wake network waits before acquiring that lock.
#[derive(Clone)]
pub struct DnsStop {
    revoked: watch::Sender<bool>,
}
impl DnsStop {
    pub fn stop(&self) {
        self.revoked.send_replace(true);
    }
}

/// Keep this exact owner after prepare/resolve errors or cancelled waiters. The
/// Provider wrapper serializes access and returns a shared lifetime adapter even
/// on partial prepare failure. A dropped owner is not a shutdown receipt.
#[must_use = "retain until shutdown returns true; partial helper work remains owned here"]
pub struct ProtectedDns {
    policy: DnsRoutingPolicy,
    endpoints: Vec<DnsEndpoint>,
    policy_source: Option<watch::Receiver<bool>>,
    stop_policy_monitor: watch::Sender<bool>,
    policy_monitor: Option<JoinHandle<()>>,
    policy_join_failed: bool,
    protector: Arc<dyn SocketProtector>,
    epoch: Option<u64>,
    prepared: bool,
    closing: bool,
    released: bool,
    revoked: watch::Sender<bool>,
    udp: Vec<UdpEntry>,
    tcp: Option<SocketOperation>,
}

impl Drop for ProtectedDns {
    fn drop(&mut self) {
        // Abandonment is never reported as successful release to external observers.
        self.revoked.send_replace(true);
    }
}

impl ProtectedDns {
    /// Numeric fixture constructor; no resolver is invoked to obtain a nameserver.
    #[cfg(test)]
    pub fn new(
        nameservers: Vec<SocketAddr>,
        protector: Arc<dyn SocketProtector>,
    ) -> io::Result<Self> {
        Self::construct(DnsRoutingPolicy::explicit(nameservers)?, protector, None)
    }

    pub fn with_policy(
        policy: DnsRoutingPolicy,
        protector: Arc<dyn SocketProtector>,
        revoked: watch::Receiver<bool>,
    ) -> io::Result<Self> {
        if watch_lost(&revoked) {
            return Err(failure("Original OS DNS policy was revoked"));
        }
        Self::construct(policy, protector, Some(revoked))
    }

    fn construct(
        policy: DnsRoutingPolicy,
        protector: Arc<dyn SocketProtector>,
        policy_source: Option<watch::Receiver<bool>>,
    ) -> io::Result<Self> {
        policy.validate()?;
        let endpoints = policy.endpoints();
        let (revoked, _) = watch::channel(false);
        let (stop_policy_monitor, _) = watch::channel(false);
        Ok(Self {
            policy,
            endpoints,
            policy_source,
            stop_policy_monitor,
            policy_monitor: None,
            policy_join_failed: false,
            protector,
            epoch: None,
            prepared: false,
            closing: false,
            released: false,
            revoked,
            udp: Vec::new(),
            tcp: None,
        })
    }

    /// Creates and protects actual independent UDP sockets; sends no DNS traffic.
    /// The retained factory protects every later TCP socket with the same epoch.
    /// Error/cancellation leaves the original factory, socket and helper owners in self.
    pub async fn prepare(&mut self, epoch: u64) -> io::Result<()> {
        if self.closing
            || self.released
            || *self.revoked.borrow()
            || self.policy_source.as_ref().is_some_and(watch_lost)
            || self.epoch.is_some_and(|original| original != epoch)
        {
            return Err(failure("DNS resolver epoch is closed or changed"));
        }
        self.epoch = Some(epoch);
        self.policy.check_links()?;
        if self.policy_monitor.is_none()
            && let Some(source) = self.policy_source.clone()
        {
            self.policy_monitor = Some(tokio::spawn(revocation_monitor(
                source,
                self.stop_policy_monitor.subscribe(),
                self.revoked.clone(),
            )));
        }
        for index in 0..self.endpoints.len() {
            if self.policy_source.as_ref().is_some_and(watch_lost) {
                self.revoked.send_replace(true);
                return Err(failure("Original OS DNS policy changed during preparation"));
            }
            if self.udp.len() == index {
                let endpoint = &self.endpoints[index];
                let address = endpoint.address;
                let bind = match address {
                    SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
                    SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
                };
                let socket = std::net::UdpSocket::bind(bind)?;
                socket.set_nonblocking(true)?;
                bind_endpoint(&socket, endpoint)?;
                let socket = UdpSocket::from_std(socket)?;
                let protection = SocketOperation::new(&socket, self.protector.as_ref(), epoch)?;
                self.udp.push(UdpEntry {
                    address,
                    socket: Some(socket),
                    protection,
                    used_ids: [0; 1024],
                });
            }
            self.udp[index].protection.drive(&self.revoked).await?;
        }
        if *self.revoked.borrow()
            || self.policy_source.as_ref().is_some_and(watch_lost)
            || self.udp.iter().any(|entry| !entry.protection.healthy())
        {
            self.revoked.send_replace(true);
            return Err(failure("DNS protection was lost during preparation"));
        }
        self.policy.check_links()?;
        self.prepared = true;
        Ok(())
    }

    pub fn revoked(&self) -> watch::Receiver<bool> {
        self.revoked.subscribe()
    }
    #[cfg(test)]
    pub fn epoch(&self) -> Option<u64> {
        self.epoch
    }
    pub fn stop_handle(&self) -> DnsStop {
        DnsStop {
            revoked: self.revoked.clone(),
        }
    }

    fn check_live(&self, epoch: u64) -> io::Result<()> {
        if !self.prepared
            || self.closing
            || self.released
            || self.epoch != Some(epoch)
            || self.policy_source.as_ref().is_some_and(watch_lost)
            || (self.policy_source.is_some()
                && self
                    .policy_monitor
                    .as_ref()
                    .is_none_or(|task| task.is_finished()))
            || *self.revoked.borrow()
            || self.udp.iter().any(|entry| !entry.protection.healthy())
            || self
                .tcp
                .as_ref()
                .is_some_and(|operation| !operation.healthy())
        {
            return Err(failure(
                "DNS resolver protection is not live for this epoch",
            ));
        }
        self.policy.check_links()?;
        Ok(())
    }

    /// A caller-cancelled TCP exchange closes its I/O handle; its retained socket,
    /// pending protection and monitor remain in self for the next call or shutdown.
    /// The upstream UnderlayResolver adapter retains its manager-owned call future.
    pub async fn resolve(
        &mut self,
        host: &str,
        port: u16,
        epoch: u64,
    ) -> io::Result<Vec<SocketAddr>> {
        self.finish_tcp().await?;
        self.check_live(epoch)?;
        if let Ok(address) = host.parse::<IpAddr>() {
            return Ok(vec![SocketAddr::new(address, port)]);
        }
        let plans = self.policy.query_plan(host)?;
        let mut addresses = Vec::new();
        let mut last_error = None;
        for plan in &plans {
            for kind in [RecordType::A, RecordType::AAAA] {
                self.check_live(epoch)?;
                match self.lookup_routed(hostname(&plan.name)?, kind, epoch).await {
                    Ok(found) => {
                        for ip in found {
                            let address = SocketAddr::new(ip, port);
                            if !addresses.contains(&address) {
                                addresses.push(address);
                            }
                            if addresses.len() > MAX_ADDRESSES {
                                return Err(invalid("DNS address limit exceeded"));
                            }
                        }
                    }
                    Err(error) => {
                        last_error = Some(error);
                        self.check_live(epoch)?;
                    }
                }
            }
            // Never merge A and AAAA results from different search expansions.
            if !addresses.is_empty() {
                break;
            }
        }
        self.check_live(epoch)?;
        if addresses.is_empty() {
            return Err(last_error.unwrap_or_else(|| {
                io::Error::new(io::ErrorKind::NotFound, "DNS name has no address")
            }));
        }
        Ok(addresses)
    }

    async fn lookup_routed(
        &mut self,
        mut name: Name,
        kind: RecordType,
        epoch: u64,
    ) -> io::Result<Vec<IpAddr>> {
        let mut visited = Vec::new();
        for _ in 0..=MAX_ALIASES {
            if visited.contains(&name) {
                return Err(invalid("DNS alias cycle"));
            }
            visited.push(name.clone());
            // Re-route each CNAME target; a private-to-public or public-to-private
            // alias must not inherit the previous question's resolver scope.
            let selected = self.policy.select(&name.to_ascii())?;
            let mut selected_answer = None;
            let mut last_error = None;
            for index in selected {
                self.check_live(epoch)?;
                match self.lookup_once(index, name.clone(), kind, epoch).await {
                    Ok(Answer::Empty) => {}
                    Ok(answer) => {
                        selected_answer = Some(answer);
                        break;
                    }
                    Err(error) => {
                        last_error = Some(error);
                        self.check_live(epoch)?;
                    }
                }
            }
            match selected_answer {
                None => {
                    return match last_error {
                        Some(error) => Err(error),
                        None => Ok(Vec::new()),
                    };
                }
                Some(Answer::Addresses(addresses)) => return Ok(addresses),
                Some(Answer::Alias(target)) => name = target,
                Some(Answer::Empty | Answer::Truncated) => {
                    return Err(invalid("DNS lookup returned an incomplete answer"));
                }
            }
        }
        Err(invalid("DNS alias limit exceeded"))
    }

    async fn lookup_once(
        &mut self,
        index: usize,
        name: Name,
        kind: RecordType,
        epoch: u64,
    ) -> io::Result<Answer> {
        let query = make_query(name, kind, self.udp[index].next_id()?);
        let wire = query
            .to_vec()
            .map_err(|_| invalid("Cannot encode DNS query"))?;
        let udp = self.exchange_udp(index, &wire, epoch).await?;
        answer_with_tcp(&query, &udp, || self.exchange_tcp(index, &wire, epoch)).await
    }

    async fn exchange_udp(&mut self, index: usize, wire: &[u8], epoch: u64) -> io::Result<Vec<u8>> {
        self.check_live(epoch)?;
        let entry = &self.udp[index];
        let socket = entry
            .socket
            .as_ref()
            .ok_or_else(|| failure("DNS socket is closed"))?;
        let address = entry.address;
        let source = match &entry.protection.state {
            ProtectionState::Ready { source, .. } => source.clone(),
            _ => return Err(failure("DNS socket protection is not ready")),
        };
        let mut revoked = self.revoked.subscribe();
        let admission = revoked.clone();
        let mut direct_loss = source.clone();
        let policy_source = self.policy_source.clone();
        let mut direct_policy_loss = self.policy_source.clone();
        let work = async move {
            socket.connect(address).await?;
            if watch_lost(&source)
                || watch_lost(&admission)
                || policy_source.as_ref().is_some_and(watch_lost)
            {
                return Err(failure("DNS protection was revoked before send"));
            }
            if socket.send(wire).await? != wire.len() {
                return Err(failure("Short DNS datagram send"));
            }
            let mut buffer = vec![0; MAX_UDP + 1];
            // Old/crossed transactions are ignored within the same fixed deadline.
            for _ in 0..16 {
                let size = socket.recv(&mut buffer).await?;
                if size > MAX_UDP {
                    return Err(invalid("DNS UDP message exceeds limit"));
                }
                if size < 2 || buffer[..2] != wire[..2] {
                    continue;
                }
                buffer.truncate(size);
                return Ok(buffer);
            }
            Err(invalid("Too many unrelated DNS responses"))
        };
        let result = tokio::select! {
            biased;
            _ = wait_optional_loss(&mut direct_policy_loss) => Err(failure("Original OS DNS policy was revoked")),
            _ = wait_lost(&mut direct_loss) => Err(failure("DNS socket protection was revoked")),
            _ = wait_lost(&mut revoked) => Err(failure("DNS protection was revoked")),
            result = tokio::time::timeout(EXCHANGE_TIMEOUT, work) => result.map_err(|_| timeout())?,
        };
        self.check_live(epoch)?;
        result
    }

    async fn exchange_tcp(&mut self, index: usize, wire: &[u8], epoch: u64) -> io::Result<Vec<u8>> {
        self.finish_tcp().await?;
        self.check_live(epoch)?;
        let endpoint = &self.endpoints[index];
        let address = endpoint.address;
        let socket = match address {
            SocketAddr::V4(_) => TcpSocket::new_v4()?,
            SocketAddr::V6(_) => TcpSocket::new_v6()?,
        };
        bind_endpoint(&socket, endpoint)?;
        self.tcp = Some(SocketOperation::new(
            &socket,
            self.protector.as_ref(),
            epoch,
        )?);
        self.tcp
            .as_mut()
            .expect("TCP owner retained")
            .drive(&self.revoked)
            .await?;
        self.check_live(epoch)?;
        let mut revoked = self.revoked.subscribe();
        let mut direct_loss = match &self.tcp.as_ref().expect("TCP owner retained").state {
            ProtectionState::Ready { source, .. } => source.clone(),
            _ => return Err(failure("DNS TCP protection is not ready")),
        };
        let source = direct_loss.clone();
        let admission = revoked.clone();
        let policy_source = self.policy_source.clone();
        let mut direct_policy_loss = self.policy_source.clone();
        let work = async move {
            let mut stream = socket.connect(address).await?;
            if watch_lost(&source)
                || watch_lost(&admission)
                || policy_source.as_ref().is_some_and(watch_lost)
            {
                return Err(failure("DNS protection was revoked before TCP send"));
            }
            stream.write_all(&(wire.len() as u16).to_be_bytes()).await?;
            stream.write_all(wire).await?;
            let size = usize::from(stream.read_u16().await?);
            if !(12..=MAX_MESSAGE).contains(&size) {
                return Err(invalid("DNS TCP message exceeds limit"));
            }
            let mut bytes = vec![0; size];
            stream.read_exact(&mut bytes).await?;
            Ok(bytes)
        };
        let result = tokio::select! {
            biased;
            _ = wait_optional_loss(&mut direct_policy_loss) => Err(failure("Original OS DNS policy was revoked")),
            _ = wait_lost(&mut direct_loss) => Err(failure("DNS TCP protection was revoked")),
            _ = wait_lost(&mut revoked) => Err(failure("DNS protection was revoked")),
            result = tokio::time::timeout(EXCHANGE_TIMEOUT, work) => result.map_err(|_| timeout()).and_then(|value| value),
        };
        // The stream is no longer usable. Retirement closes the helper's marked
        // duplicate; it never unmarks a TCP socket with outstanding retransmissions.
        let live = self.check_live(epoch);
        self.finish_tcp().await?;
        live?;
        result
    }

    async fn finish_tcp(&mut self) -> io::Result<()> {
        if let Some(operation) = &mut self.tcp {
            if !operation.retire(&self.revoked).await? {
                return Err(failure(
                    "DNS TCP protected socket retirement remains pending",
                ));
            }
            self.tcp = None;
        }
        Ok(())
    }

    /// Caller first closes VPN route/forwarding admission. The adapter must revoke
    /// resolver admission before waiting for its serial access lock. This method
    /// closes owned I/O handles, joins every monitor and retires every exact helper
    /// owner by final close with its mark preserved. False/error retains self.
    pub async fn shutdown(&mut self) -> io::Result<bool> {
        self.closing = true;
        self.prepared = false;
        self.revoked.send_replace(true);
        for entry in &mut self.udp {
            entry.socket.take();
        }
        if let Some(operation) = &mut self.tcp {
            if !operation.retire(&self.revoked).await? {
                return Ok(false);
            }
            self.tcp = None;
        }
        while let Some(entry) = self.udp.last_mut() {
            if !entry.protection.retire(&self.revoked).await? {
                return Ok(false);
            }
            self.udp.pop();
        }
        self.stop_policy_monitor.send_replace(true);
        if let Some(task) = &mut self.policy_monitor {
            let joined = task.await;
            self.policy_monitor = None;
            self.policy_join_failed |= joined.is_err();
        }
        if self.policy_join_failed {
            return Err(failure("OS DNS policy monitor did not join normally"));
        }
        self.released = true;
        Ok(true)
    }
}

fn bind_endpoint(socket: &impl AsFd, endpoint: &DnsEndpoint) -> io::Result<()> {
    if let Some(link) = &endpoint.link {
        link.check()?;
        let index = std::num::NonZeroU32::new(link.ifindex)
            .ok_or_else(|| invalid("DNS link index is zero"))?;
        let socket = SockRef::from(socket);
        match endpoint.address {
            SocketAddr::V4(_) => socket.bind_device_by_index_v4(Some(index))?,
            SocketAddr::V6(_) => socket.bind_device_by_index_v6(Some(index))?,
        }
        link.check()?;
    }
    Ok(())
}

async fn wait_optional_loss(source: &mut Option<watch::Receiver<bool>>) {
    if let Some(source) = source {
        wait_lost(source).await;
    } else {
        std::future::pending::<()>().await;
    }
}

fn watch_lost(source: &watch::Receiver<bool>) -> bool {
    *source.borrow() || source.has_changed().is_err()
}
async fn wait_lost(source: &mut watch::Receiver<bool>) {
    loop {
        if watch_lost(source) {
            return;
        }
        if source.changed().await.is_err() {
            return;
        }
    }
}
fn failure(message: &'static str) -> io::Error {
    io::Error::other(message)
}
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn timeout() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "Underlay DNS exchange timed out")
}

#[cfg(test)]
mod tests {
    use super::*;
    use hickory_proto::rr::{
        Record,
        rdata::{A, CNAME},
    };

    fn fixture() -> (Message, Message) {
        let mut query = Message::new(17, MessageType::Query, OpCode::Query);
        query.queries.push(Query::query(
            hostname("bootstrap.example").unwrap(),
            RecordType::A,
        ));
        let mut response = Message::response(17, OpCode::Query);
        response.queries = query.queries.clone();
        (query, response)
    }

    #[test]
    fn accepts_only_addresses_bound_to_the_question_or_its_alias_chain() {
        let (query, mut response) = fixture();
        response.answers.push(Record::from_rdata(
            hostname("other.example").unwrap(),
            1,
            RData::A(A::new(192, 0, 2, 1)),
        ));
        assert!(matches!(
            parse_answer(&response.to_vec().unwrap(), &query).unwrap(),
            Answer::Empty
        ));
        let target = hostname("target.example").unwrap();
        response.answers.push(Record::from_rdata(
            query.queries[0].name.clone(),
            1,
            RData::CNAME(CNAME(target.clone())),
        ));
        response.answers.push(Record::from_rdata(
            target,
            1,
            RData::A(A::new(192, 0, 2, 2)),
        ));
        assert!(
            matches!(parse_answer(&response.to_vec().unwrap(), &query).unwrap(), Answer::Addresses(ips) if ips == vec![IpAddr::V4(Ipv4Addr::new(192, 0, 2, 2))])
        );
    }

    #[test]
    fn rejects_transaction_question_and_trailing_data_mismatches() {
        let (query, mut response) = fixture();
        response.metadata.id += 1;
        assert!(parse_answer(&response.to_vec().unwrap(), &query).is_err());
        response.metadata.id = query.metadata.id;
        response.queries[0].query_type = RecordType::AAAA;
        assert!(parse_answer(&response.to_vec().unwrap(), &query).is_err());
        response.queries = query.queries.clone();
        let mut wire = response.to_vec().unwrap();
        wire.push(0);
        assert!(parse_answer(&wire, &query).is_err());
    }

    #[test]
    fn truncated_udp_validates_question_before_tcp_fallback() {
        let (query, mut response) = fixture();
        response.metadata.truncation = true;
        let mut wire = response.to_vec().unwrap();
        wire[7] = 1; // The truncated RR is absent, but the question is complete.
        assert!(matches!(
            parse_answer(&wire, &query).unwrap(),
            Answer::Truncated
        ));
        wire.truncate(14);
        assert!(parse_answer(&wire, &query).is_err());
    }

    #[test]
    fn rejects_excess_record_counts_before_allocating_records() {
        let (query, response) = fixture();
        let mut wire = response.to_vec().unwrap();
        wire[6..8].copy_from_slice(&u16::MAX.to_be_bytes());
        assert!(parse_answer(&wire, &query).is_err());
    }

    #[test]
    fn rejects_alias_cycles_and_conflicting_aliases() {
        let (query, mut response) = fixture();
        let name = query.queries[0].name.clone();
        response.answers.push(Record::from_rdata(
            name.clone(),
            1,
            RData::CNAME(CNAME(name.clone())),
        ));
        assert!(parse_answer(&response.to_vec().unwrap(), &query).is_err());
        response.answers.push(Record::from_rdata(
            name,
            1,
            RData::CNAME(CNAME(hostname("target.example").unwrap())),
        ));
        assert!(parse_answer(&response.to_vec().unwrap(), &query).is_err());
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use std::{
        collections::VecDeque,
        sync::atomic::{AtomicUsize, Ordering},
        task::Poll,
    };
    use tokio::sync::oneshot;

    // These fixtures contain no file descriptors and perform no socket/helper I/O.
    // They qualify ownership transitions; actual final marked-FD closure remains
    // a separate helper integration obligation.
    #[derive(Default)]
    struct Counts {
        applications: AtomicUsize,
        retirement_waiters: AtomicUsize,
        retirement_requests: AtomicUsize,
        owner_drops: AtomicUsize,
    }

    struct MockOwner {
        revoked: watch::Sender<bool>,
        counts: Arc<Counts>,
        pending: Option<oneshot::Receiver<()>>,
        entered: bool,
        replies: VecDeque<io::Result<bool>>,
    }
    impl MockOwner {
        fn new(counts: Arc<Counts>) -> Self {
            Self {
                revoked: watch::channel(false).0,
                counts,
                pending: None,
                entered: false,
                replies: VecDeque::new(),
            }
        }
    }
    impl Drop for MockOwner {
        fn drop(&mut self) {
            self.counts.owner_drops.fetch_add(1, Ordering::SeqCst);
        }
    }
    impl Protection for MockOwner {
        fn revoked(&self) -> watch::Receiver<bool> {
            self.revoked.subscribe()
        }
        fn retire(&mut self) -> Work<'_, io::Result<bool>> {
            Box::pin(async move {
                self.counts
                    .retirement_waiters
                    .fetch_add(1, Ordering::SeqCst);
                if !self.entered {
                    self.entered = true;
                    self.counts
                        .retirement_requests
                        .fetch_add(1, Ordering::SeqCst);
                }
                if let Some(pending) = &mut self.pending {
                    pending
                        .await
                        .map_err(|_| failure("mock retirement cancelled"))?;
                    self.pending = None;
                }
                self.replies.pop_front().unwrap_or(Ok(true))
            })
        }
    }

    fn operation(future: Work<'static, ProtectionResult>) -> SocketOperation {
        SocketOperation {
            socket: None,
            state: ProtectionState::Applying(future),
            stop_monitor: watch::channel(false).0,
            monitor: None,
        }
    }
    async fn poll_pending<F: Future>(mut future: Pin<&mut F>) {
        std::future::poll_fn(|context| {
            assert!(future.as_mut().poll(context).is_pending());
            Poll::Ready(())
        })
        .await;
    }

    #[tokio::test]
    async fn cancelled_apply_waiter_retains_exact_future_and_joins_monitor_on_retirement() {
        let counts = Arc::new(Counts::default());
        let owner = MockOwner::new(counts.clone());
        let (complete, entered) = oneshot::channel();
        let work_counts = counts.clone();
        let mut operation = operation(Box::pin(async move {
            work_counts.applications.fetch_add(1, Ordering::SeqCst);
            entered.await.unwrap();
            ProtectionResult::Ready(Box::new(owner))
        }));
        let (revoked, _) = watch::channel(false);
        let mut waiter = Box::pin(operation.drive(&revoked));
        poll_pending(waiter.as_mut()).await;
        drop(waiter);
        assert!(matches!(&operation.state, ProtectionState::Applying(_)));
        assert_eq!(counts.owner_drops.load(Ordering::SeqCst), 0);
        complete.send(()).unwrap();
        operation.drive(&revoked).await.unwrap();
        assert!(operation.monitor.is_some());
        assert!(operation.retire(&revoked).await.unwrap());
        assert!(operation.monitor.is_none());
        assert!(matches!(&operation.state, ProtectionState::Released));
        assert_eq!(counts.applications.load(Ordering::SeqCst), 1);
        assert_eq!(counts.retirement_requests.load(Ordering::SeqCst), 1);
        assert_eq!(counts.owner_drops.load(Ordering::SeqCst), 1);
        assert!(!*revoked.borrow());
    }

    #[tokio::test]
    async fn retirement_finishes_original_apply_after_both_waiters_are_cancelled() {
        let counts = Arc::new(Counts::default());
        let owner = MockOwner::new(counts.clone());
        let (complete, entered) = oneshot::channel();
        let work_counts = counts.clone();
        let mut operation = operation(Box::pin(async move {
            work_counts.applications.fetch_add(1, Ordering::SeqCst);
            entered.await.unwrap();
            ProtectionResult::Ready(Box::new(owner))
        }));
        let (revoked, _) = watch::channel(false);
        let mut applying = Box::pin(operation.drive(&revoked));
        poll_pending(applying.as_mut()).await;
        drop(applying);
        let mut retiring = Box::pin(operation.retire(&revoked));
        poll_pending(retiring.as_mut()).await;
        drop(retiring);
        assert!(matches!(&operation.state, ProtectionState::Applying(_)));
        assert!(operation.monitor.is_none());
        assert_eq!(counts.applications.load(Ordering::SeqCst), 1);
        assert_eq!(counts.retirement_requests.load(Ordering::SeqCst), 0);
        assert_eq!(counts.owner_drops.load(Ordering::SeqCst), 0);

        complete.send(()).unwrap();
        assert!(operation.retire(&revoked).await.unwrap());
        assert!(operation.monitor.is_none());
        assert!(matches!(&operation.state, ProtectionState::Released));
        assert_eq!(counts.applications.load(Ordering::SeqCst), 1);
        assert_eq!(counts.retirement_requests.load(Ordering::SeqCst), 1);
        assert_eq!(counts.owner_drops.load(Ordering::SeqCst), 1);
        assert!(!*revoked.borrow());
    }

    #[tokio::test]
    async fn cancelled_retirement_waiter_reconciles_same_owner_and_request() {
        let counts = Arc::new(Counts::default());
        let mut owner = MockOwner::new(counts.clone());
        let (complete, pending) = oneshot::channel();
        owner.pending = Some(pending);
        let mut operation = operation(Box::pin(
            async move { ProtectionResult::Ready(Box::new(owner)) },
        ));
        let (revoked, _) = watch::channel(false);
        operation.drive(&revoked).await.unwrap();
        // Poll through monitor shutdown until the mock's actual retirement wait.
        let mut waiter = Box::pin(operation.retire(&revoked));
        tokio::time::timeout(
            Duration::from_secs(5),
            std::future::poll_fn(|context| {
                assert!(waiter.as_mut().poll(context).is_pending());
                if counts.retirement_requests.load(Ordering::SeqCst) == 1 {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            }),
        )
        .await
        .expect("monitor join must reach retained retirement request");
        drop(waiter);
        assert!(operation.monitor.is_none());
        assert_eq!(counts.owner_drops.load(Ordering::SeqCst), 0);
        complete.send(()).unwrap();
        assert!(operation.retire(&revoked).await.unwrap());
        assert_eq!(counts.retirement_waiters.load(Ordering::SeqCst), 2);
        assert_eq!(counts.retirement_requests.load(Ordering::SeqCst), 1);
        assert_eq!(counts.owner_drops.load(Ordering::SeqCst), 1);
    }

    struct UnusedProtector;
    impl SocketProtector for UnusedProtector {
        fn protect_dns_socket(&self, _: OwnedFd, _: u64) -> Work<'static, ProtectionResult> {
            panic!("mock lifecycle tests must not create sockets")
        }
    }

    #[tokio::test]
    async fn partial_prepare_shutdown_keeps_original_epoch_owner_through_false_error_and_retry() {
        let counts = Arc::new(Counts::default());
        let mut owner = MockOwner::new(counts.clone());
        owner.replies = VecDeque::from([Ok(false), Err(failure("mock close pending")), Ok(true)]);
        let (complete, entered) = oneshot::channel();
        let work_counts = counts.clone();
        let protection = operation(Box::pin(async move {
            work_counts.applications.fetch_add(1, Ordering::SeqCst);
            entered.await.unwrap();
            ProtectionResult::Failed {
                error: failure("mock partial mark failure"),
                pending: Some(Box::new(owner)),
            }
        }));
        let address = SocketAddr::from((Ipv4Addr::new(192, 0, 2, 53), 53));
        let mut resolver = ProtectedDns::new(vec![address], Arc::new(UnusedProtector)).unwrap();
        resolver.epoch = Some(7);
        resolver.udp.push(UdpEntry {
            address,
            socket: None,
            protection,
            used_ids: [0; 1024],
        });
        let mut waiter = Box::pin(resolver.shutdown());
        poll_pending(waiter.as_mut()).await;
        drop(waiter);
        assert_eq!(resolver.epoch(), Some(7));
        assert!(matches!(
            &resolver.udp[0].protection.state,
            ProtectionState::Applying(_)
        ));
        complete.send(()).unwrap();
        assert!(!resolver.shutdown().await.unwrap());
        assert_eq!(resolver.udp.len(), 1);
        assert_eq!(counts.owner_drops.load(Ordering::SeqCst), 0);
        assert!(resolver.shutdown().await.is_err());
        assert_eq!(resolver.epoch(), Some(7));
        assert_eq!(counts.owner_drops.load(Ordering::SeqCst), 0);
        assert!(resolver.shutdown().await.unwrap());
        assert!(resolver.udp.is_empty());
        assert_eq!(resolver.epoch(), Some(7));
        assert_eq!(counts.applications.load(Ordering::SeqCst), 1);
        assert_eq!(counts.retirement_requests.load(Ordering::SeqCst), 1);
        assert_eq!(counts.retirement_waiters.load(Ordering::SeqCst), 3);
        assert_eq!(counts.owner_drops.load(Ordering::SeqCst), 1);
        assert!(resolver.prepare(8).await.is_err());
    }

    #[tokio::test]
    async fn backend_revocation_is_published_and_its_monitor_is_joined() {
        let counts = Arc::new(Counts::default());
        let owner = MockOwner::new(counts.clone());
        let source = owner.revoked.clone();
        let mut operation = operation(Box::pin(
            async move { ProtectionResult::Ready(Box::new(owner)) },
        ));
        let (revoked, mut observed) = watch::channel(false);
        operation.drive(&revoked).await.unwrap();
        source.send_replace(true);
        tokio::time::timeout(Duration::from_secs(5), wait_lost(&mut observed))
            .await
            .expect("monitor must publish backend revocation");
        assert!(!operation.healthy());
        assert!(operation.retire(&revoked).await.unwrap());
        assert!(operation.monitor.is_none());
        assert_eq!(counts.owner_drops.load(Ordering::SeqCst), 1);
    }

    fn require_send<T: Send>(_: T) {}
    #[allow(dead_code)]
    fn public_resolver_futures_are_send(resolver: &mut ProtectedDns) {
        require_send(resolver.prepare(7));
        require_send(resolver.resolve("bootstrap.example", 443, 7));
        require_send(resolver.shutdown());
    }
}

#[cfg(test)]
#[path = "protected_dns_monitor_tests.rs"]
mod monitor_tests;
