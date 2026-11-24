//! Explicit Provider bootstrap DNS for a locally approved operation. Constructed
//! before any tunnel route is changed. OS-managed DNS uses a separate contract.
use super::{
    windows_bootstrap_write::{WriteMode, send_when_writable},
    windows_underlay_driver::WindowsReservation,
};
use centeral_sdk::underlay::LeaseBinding;
use hickory_proto::rr::RecordType;
use libudx_windows_unicast::{self as native, Family, Path};
use std::{
    collections::BTreeSet,
    io,
    net::{IpAddr, SocketAddr},
    os::windows::io::AsSocket,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    net::{TcpSocket, UdpSocket},
    sync::watch,
};
#[path = "underlay/dns_wire.rs"]
mod dns_wire;

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Original bootstrap DNS approval unavailable",
    )
}
fn stopped(w: &watch::Receiver<bool>) -> bool {
    *w.borrow() || w.has_changed().is_err()
}

/// Only a trusted local settings/consent owner may hold the sender. The remote
/// exit's negotiated DNS addresses belong inside the tunnel and never enter here.
pub(super) struct BootstrapConsent {
    binding: LeaseBinding,
    server: SocketAddr,
    questions: BTreeSet<(String, bool)>, // canonical absolute name, true for AAAA
    revoked: watch::Sender<bool>,
}
impl BootstrapConsent {
    pub(super) fn for_local_review(
        binding: LeaseBinding,
        server: SocketAddr,
        questions: &[(String, bool)],
    ) -> io::Result<Self> {
        let invalid_ip = match server.ip() {
            IpAddr::V4(v) => {
                v.is_broadcast() || v.is_multicast() || v.is_loopback() || v.is_unspecified()
            }
            IpAddr::V6(v) => {
                v.to_ipv4_mapped().is_some()
                    || v.is_multicast()
                    || v.is_loopback()
                    || v.is_unspecified()
            }
        };
        if matches!(server, SocketAddr::V6(v) if v.ip().is_unicast_link_local() && v.scope_id()==0)
        {
            return Err(denied());
        }
        if !binding.is_valid()
            || server.port() == 0
            || invalid_ip
            || questions.is_empty()
            || questions.len() > 128
        {
            return Err(denied());
        }
        let mut names = BTreeSet::new();
        for (name, aaaa) in questions {
            names.insert((
                dns_wire::hostname(name)?.to_ascii().to_ascii_lowercase(),
                *aaaa,
            ));
        }
        let (revoked, _) = watch::channel(false);
        Ok(Self {
            binding,
            server,
            questions: names,
            revoked,
        })
    }
    pub(super) fn binding(&self) -> &LeaseBinding {
        &self.binding
    }
    pub(super) fn questions(&self) -> impl Iterator<Item = (&str, bool)> {
        self.questions.iter().map(|(n, a)| (n.as_str(), *a))
    }
    pub(super) fn server(&self) -> SocketAddr {
        self.server
    }
    pub(super) fn revoke(&self) {
        self.revoked.send_replace(true);
    }
}
impl Drop for BootstrapConsent {
    fn drop(&mut self) {
        self.revoke()
    }
}

pub(super) struct WindowsBootstrapDns {
    server: SocketAddr,
    original: std::sync::Weak<WindowsReservation>,
    original_path: Path,
    path: Path,
    stop: watch::Receiver<bool>,
    source: watch::Receiver<bool>,
    questions: BTreeSet<(String, bool)>,
}
impl WindowsBootstrapDns {
    pub(super) fn prepare(
        original: Arc<WindowsReservation>,
        binding: &LeaseBinding,
        consent: &BootstrapConsent,
    ) -> io::Result<Self> {
        if binding != &consent.binding || !original.matches_binding(binding) {
            return Err(denied());
        }
        let (local, remote) = original.original_addresses().map_err(|_| denied())?;
        let original_path = Path::lookup(local, remote)?;
        let path = Path::lookup(wildcard(consent.server), consent.server)?;
        if !original_path.same_adapter(path) {
            return Err(denied());
        }
        if let SocketAddr::V6(v) = consent.server
            && v.scope_id() != 0
            && v.scope_id() != path.index
        {
            return Err(denied());
        }
        let value = Self {
            source: original.loss(),
            original: Arc::downgrade(&original),
            server: consent.server,
            original_path,
            path,
            stop: consent.revoked.subscribe(),
            questions: consent.questions.clone(),
        };
        value.check()?;
        Ok(value)
    }
    pub(super) fn validate_original(&self) -> io::Result<()> {
        self.check()
    }

    fn check(&self) -> io::Result<()> {
        let original = self.original.upgrade().ok_or_else(denied)?;
        original.check_current().map_err(|_| denied())?;
        let (local, remote) = original.original_addresses().map_err(|_| denied())?;
        if stopped(&self.stop)
            || stopped(&self.source)
            || !self.original_path.still_routes(local, remote)?
            || !self.path.still_routes(wildcard(self.server), self.server)?
        {
            return Err(denied());
        }
        Ok(())
    }
    fn family(&self) -> Family {
        if self.server.is_ipv4() {
            Family::V4
        } else {
            Family::V6
        }
    }
    fn protect(&self, socket: &impl AsSocket) -> io::Result<()> {
        self.check()?;
        if native::get(socket.as_socket(), self.family())? != 0 {
            return Err(denied());
        }
        native::set(socket.as_socket(), self.family(), self.path.index)?;
        self.check_bound(socket)
    }
    fn check_bound(&self, socket: &impl AsSocket) -> io::Result<()> {
        self.check()?;
        if native::get(socket.as_socket(), self.family())? != self.path.index {
            return Err(denied());
        }
        Ok(())
    }
    async fn tcp(&self, wire: &[u8], fence: &libudx::WindowsResolverFence) -> io::Result<Vec<u8>> {
        let socket = if self.server.is_ipv4() {
            TcpSocket::new_v4()?
        } else {
            TcpSocket::new_v6()?
        };
        self.protect(&socket)?;
        self.check_bound(&socket)?;
        let connect = socket.connect(self.server);
        tokio::pin!(connect);
        let mut stream = std::future::poll_fn(|cx| {
            match fence.io(|| Ok(std::future::Future::poll(connect.as_mut(), cx))) {
                Ok(result) => result,
                Err(e) => std::task::Poll::Ready(Err(e)),
            }
        })
        .await?;
        self.check_bound(&stream)?;
        if stream.peer_addr()? != self.server {
            return Err(denied());
        }
        let length =
            u16::try_from(wire.len()).map_err(|_| io::Error::other("oversize DNS query"))?;
        let mut request = Vec::with_capacity(wire.len() + 2);
        request.extend_from_slice(&length.to_be_bytes());
        request.extend_from_slice(wire);
        send_when_writable(
            &request,
            WriteMode::Stream,
            || stream.writable(),
            |bytes| {
                self.check_bound(&stream)?;
                fence.io(|| stream.try_write(bytes))
            },
        )
        .await?;
        let len = usize::from(stream.read_u16().await?);
        if !(12..=dns_wire::MAX_MESSAGE).contains(&len) {
            return Err(io::Error::other("invalid DNS TCP length"));
        }
        let mut response = vec![0; len];
        stream.read_exact(&mut response).await?;
        self.check_bound(&stream)?;
        Ok(response)
    }
    async fn question(
        &self,
        host: &str,
        aaaa: bool,
        fence: &libudx::WindowsResolverFence,
    ) -> io::Result<dns_wire::Answer> {
        let name = dns_wire::hostname(host)?;
        if !self
            .questions
            .contains(&(name.to_ascii().to_ascii_lowercase(), aaaa))
        {
            return Err(denied());
        }
        self.check()?;
        let mut random = [0; 2];
        getrandom::fill(&mut random)
            .map_err(|_| io::Error::other("DNS transaction ID unavailable"))?;
        let query = dns_wire::make_query(
            name,
            if aaaa {
                RecordType::AAAA
            } else {
                RecordType::A
            },
            u16::from_ne_bytes(random),
        );
        let wire = query.to_vec().map_err(io::Error::other)?;
        let socket = UdpSocket::bind(wildcard(self.server)).await?;
        self.protect(&socket)?;
        socket.connect(self.server).await?;
        self.check_bound(&socket)?;
        if socket.peer_addr()? != self.server {
            return Err(denied());
        }
        send_when_writable(
            &wire,
            WriteMode::Datagram,
            || socket.writable(),
            |bytes| {
                self.check_bound(&socket)?;
                fence.io(|| socket.try_send(bytes))
            },
        )
        .await?;
        let mut buf = [0u8; 4097];
        let len = socket.recv(&mut buf).await?;
        if len == buf.len() {
            return Err(io::Error::other("DNS UDP response too large"));
        }
        self.check_bound(&socket)?;
        dns_wire::answer_with_tcp(&query, &buf[..len], || self.tcp(&wire, fence)).await
    }
    async fn lookup(
        &self,
        host: &str,
        aaaa: bool,
        fence: &libudx::WindowsResolverFence,
    ) -> io::Result<Vec<IpAddr>> {
        let original = self.original.upgrade().ok_or_else(denied)?;
        let _owned_io = original.enter_dns().await.map_err(|_| denied())?;
        let mut stop = self.stop.clone();
        let mut source = self.source.clone();
        let work = async {
            let mut name = host.to_owned();
            let mut seen = BTreeSet::new();
            for _ in 0..=dns_wire::MAX_ALIASES {
                if !seen.insert(name.to_ascii_lowercase()) {
                    break;
                }
                match self.question(&name, aaaa, fence).await? {
                    dns_wire::Answer::Addresses(addrs) => return Ok(addrs),
                    dns_wire::Answer::Empty => return Ok(Vec::new()),
                    dns_wire::Answer::Alias(alias) => name = alias.to_ascii(),
                    dns_wire::Answer::Truncated => break,
                }
            }
            Err(io::Error::other("DNS alias chain not resolved"))
        };
        let result = tokio::select! { biased;
            _=stop.wait_for(|v|*v)=>Err(denied()),
            _=source.wait_for(|v|*v)=>Err(denied()),
            r=tokio::time::timeout(Duration::from_secs(3),work)=>r.map_err(|_|io::Error::from(io::ErrorKind::TimedOut))?,
        }?;
        self.check()?;
        fence.io(|| Ok(result))
    }
}
fn wildcard(server: SocketAddr) -> SocketAddr {
    if server.is_ipv4() {
        SocketAddr::from(([0, 0, 0, 0], 0))
    } else {
        SocketAddr::from(([0u16; 8], 0))
    }
}

impl libudx::WindowsBootstrapResolver for WindowsBootstrapDns {
    fn resolve<'a>(
        &'a self,
        host: &'a str,
        port: u16,
        fence: libudx::WindowsResolverFence,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'a>>
    {
        Box::pin(async move {
            let mut addresses = Vec::new();
            let name = dns_wire::hostname(host)?.to_ascii().to_ascii_lowercase();
            for aaaa in [false, true] {
                if !self.questions.contains(&(name.clone(), aaaa)) {
                    continue;
                }
                for ip in self.lookup(&name, aaaa, &fence).await? {
                    let addr = SocketAddr::new(ip, port);
                    if !addresses.contains(&addr) {
                        addresses.push(addr)
                    }
                    if addresses.len() > dns_wire::MAX_ADDRESSES {
                        return Err(io::Error::other("DNS address limit exceeded"));
                    }
                }
            }
            if addresses.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "no approved bootstrap DNS address",
                ));
            }
            self.check()?;
            fence.io(|| Ok(addresses))
        })
    }
}
