use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::error::Result;

use super::network::{
    IpFamily, LookupResult, NetworkInterface, NetworkInterfacesWatcher, is_ip, is_ipv4, is_ipv6,
    network_interfaces,
};
use super::socket::UdxSocketOptions;

/// Shared handle to a UDX runtime, held by sockets and streams.
///
/// External code can retain this handle to create another [`UdxRuntime`] that
/// shares the same logical runtime context.
pub struct RuntimeHandle {
    #[cfg(any(unix, windows))]
    pub(crate) underlay: Arc<super::underlay::UnderlayManager>,
    pub(crate) bytes_tx: AtomicU64,
    pub(crate) packets_tx: AtomicU64,
    pub(crate) bytes_rx: AtomicU64,
    pub(crate) packets_rx: AtomicU64,
}

/// Aggregate UDP traffic counters for one UDX runtime.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UdxRuntimeStats {
    pub bytes_transmitted: u64,
    pub packets_transmitted: u64,
    pub bytes_received: u64,
    pub packets_received: u64,
    /// Kernel-reported receive drops when available. Current libudx initializes
    /// this statistic to an unknown sentinel (`-1`) and does not update it;
    /// Rust represents that state explicitly as `None`.
    pub packets_dropped_by_kernel: Option<u64>,
}

/// Owns and drives the UDX protocol runtime.
///
/// Sockets and streams are created through this runtime. In the native
/// implementation the runtime is lightweight — it relies on the ambient
/// tokio executor for async I/O.
pub struct UdxRuntime {
    handle: Arc<RuntimeHandle>,
}

impl UdxRuntime {
    /// Create a new owning runtime.
    pub fn new() -> Result<Self> {
        Ok(Self {
            handle: Arc::new(RuntimeHandle {
                #[cfg(any(unix, windows))]
                underlay: Arc::new(super::underlay::UnderlayManager::new()),
                bytes_tx: AtomicU64::new(0),
                packets_tx: AtomicU64::new(0),
                bytes_rx: AtomicU64::new(0),
                packets_rx: AtomicU64::new(0),
            }),
        })
    }

    /// Create a non-owning runtime that shares another runtime's handle.
    pub fn shared(handle: Arc<RuntimeHandle>) -> Self {
        Self { handle }
    }

    /// Return a shared handle to this runtime.
    pub fn handle(&self) -> Arc<RuntimeHandle> {
        Arc::clone(&self.handle)
    }

    /// Prepare exact socket and resolver coverage before enabling VPN routes.
    /// An incomplete attempt retains its cleanup owner; it never permits routes.
    #[cfg(unix)]
    pub async fn prepare_underlay(
        &self,
        policy: Arc<super::underlay::UnderlayPolicy>,
    ) -> std::io::Result<super::underlay::UnderlayCoverageAttempt> {
        self.handle.underlay.prepare(policy).await
    }

    /// Recover retained coverage ownership after cancellation or partial failure.
    #[cfg(unix)]
    pub fn recover_underlay(&self) -> Option<super::underlay::UnderlayCoverageLease> {
        self.handle.underlay.recover()
    }

    /// Recover only the exact policy object's retained coverage ownership.
    /// Equal numeric epochs do not authorize recovery of another policy.
    #[cfg(unix)]
    pub fn recover_underlay_for(
        &self,
        policy: &Arc<super::underlay::UnderlayPolicy>,
    ) -> Option<super::underlay::UnderlayCoverageLease> {
        self.handle.underlay.recover_for(policy)
    }

    /// Whether two runtime handles own the same sockets and protection policy.
    pub fn same_runtime(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.handle, &other.handle)
    }

    /// Whether this runtime requires protected underlay socket and DNS access.
    /// A preparing or revoked protection policy still requires protection.
    pub fn underlay_requires_protection(&self) -> bool {
        #[cfg(unix)]
        {
            self.handle.underlay.requires_protection()
        }
        #[cfg(windows)]
        {
            self.handle.underlay.requires_protection()
        }
        #[cfg(not(any(unix, windows)))]
        {
            false
        }
    }

    /// Resolve through this runtime's ordinary or protected resolver.
    /// Protected resolution never falls back to the operating-system resolver.
    pub async fn resolve_underlay(
        &self,
        host: &str,
        port: u16,
    ) -> Result<Vec<std::net::SocketAddr>> {
        #[cfg(unix)]
        {
            Ok(self.handle.underlay.resolve(host, port).await?)
        }
        #[cfg(windows)]
        {
            self.handle.underlay.resolve(host, port).await
        }
        #[cfg(not(any(unix, windows)))]
        {
            Ok(tokio::net::lookup_host((host, port)).await?.collect())
        }
    }

    /// Aggregate UDP traffic counters across sockets created by this runtime.
    pub fn stats(&self) -> UdxRuntimeStats {
        UdxRuntimeStats {
            bytes_transmitted: self.handle.bytes_tx.load(Ordering::Relaxed),
            packets_transmitted: self.handle.packets_tx.load(Ordering::Relaxed),
            bytes_received: self.handle.bytes_rx.load(Ordering::Relaxed),
            packets_received: self.handle.packets_rx.load(Ordering::Relaxed),
            packets_dropped_by_kernel: None,
        }
    }

    /// Return true when `host` is an IPv4 literal.
    pub fn is_ipv4(host: &str) -> bool {
        is_ipv4(host)
    }

    /// Return true when `host` is an IPv6 literal, including scoped IPv6
    /// literals accepted by `udx-native`.
    pub fn is_ipv6(host: &str) -> bool {
        is_ipv6(host)
    }

    /// Return `4`, `6`, or `0`, matching `udx-native`'s `UDX.isIP()`.
    pub fn is_ip(host: &str) -> u8 {
        is_ip(host)
    }

    /// Snapshot the host's network-interface addresses.
    pub fn network_interfaces(&self) -> Result<Vec<NetworkInterface>> {
        network_interfaces()
    }

    /// Watch for host network-interface changes.
    ///
    /// The default 250 ms poll interval is deliberately bounded and the task
    /// is aborted on watcher drop, so callers do not inherit a detached task.
    pub fn watch_network_interfaces(&self) -> Result<NetworkInterfacesWatcher> {
        self.watch_network_interfaces_with_interval(Duration::from_millis(250))
    }

    /// Watch network interfaces with an explicit polling interval.
    pub fn watch_network_interfaces_with_interval(
        &self,
        poll_interval: Duration,
    ) -> Result<NetworkInterfacesWatcher> {
        NetworkInterfacesWatcher::new(poll_interval)
    }

    /// Resolve one IP for `host`, optionally constrained by address family.
    pub async fn lookup(&self, host: &str, family: IpFamily) -> Result<LookupResult> {
        // A zone suffix needs OS interface resolution, so it follows the same
        // admission path as hostnames. Plain IP literals require no OS call.
        let ip = if let Ok(ip) = host.parse::<std::net::IpAddr>() {
            if !family.matches(ip) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AddrNotAvailable,
                    "address family does not match lookup request",
                )
                .into());
            }
            ip
        } else {
            self.resolve_underlay(host, 0)
                .await?
                .into_iter()
                .map(|address| address.ip())
                .find(|ip| family.matches(*ip))
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::AddrNotAvailable,
                        format!("no {family:?} address found for {host}"),
                    )
                })?
        };
        Ok(LookupResult {
            host: ip,
            family: if ip.is_ipv4() {
                IpFamily::Ipv4
            } else {
                IpFamily::Ipv6
            },
        })
    }

    /// Resolve one IPv4 or IPv6 address for `host`.
    pub async fn lookup_any(&self, host: &str) -> Result<LookupResult> {
        self.lookup(host, IpFamily::Any).await
    }

    /// Create a new unbound UDP socket.
    pub async fn create_socket(&self) -> Result<super::socket::UdxSocket> {
        self.create_socket_with_options(UdxSocketOptions::default())
            .await
    }

    /// Create a new unbound UDP socket with bind options corresponding to
    /// `udx-native`'s `{ ipv6Only, reuseAddress }` constructor options.
    pub async fn create_socket_with_options(
        &self,
        options: UdxSocketOptions,
    ) -> Result<super::socket::UdxSocket> {
        let socket = super::socket::UdxSocket::new(options, Arc::clone(&self.handle));
        #[cfg(windows)]
        socket.declare_destination(None)?;
        Ok(socket)
    }

    /// A private, destination-restricted original. All clones and raw/stream
    /// senders enforce the restriction, including before a VPN operation.
    #[cfg(windows)]
    pub(crate) fn create_bounded_udp(
        &self,
        options: UdxSocketOptions,
        peer: std::net::SocketAddr,
    ) -> Result<super::socket::UdxSocket> {
        let socket = super::socket::UdxSocket::new(options, Arc::clone(&self.handle));
        socket.declare_destination(Some(peer))?;
        Ok(socket)
    }

    /// Create a new stream with the given local identifier.
    pub async fn create_stream(&self, local_id: u32) -> Result<super::stream::UdxStream> {
        tracing::debug!(local_id, "stream created");
        Ok(super::stream::UdxStream::new(local_id))
    }
}
