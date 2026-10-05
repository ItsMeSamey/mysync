use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::error::Result;

use super::network::{
    IpFamily, LookupResult, NetworkInterface, NetworkInterfacesWatcher, is_ip, is_ipv4, is_ipv6,
    lookup, network_interfaces,
};
use super::socket::UdxSocketOptions;

/// Shared handle to a UDX runtime, held by sockets and streams.
///
/// External code can retain this handle to create another [`UdxRuntime`] that
/// shares the same logical runtime context.
pub struct RuntimeHandle {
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
        lookup(host, family).await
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
        Ok(super::socket::UdxSocket::new(
            options,
            Arc::clone(&self.handle),
        ))
    }

    /// Create a new stream with the given local identifier.
    pub async fn create_stream(&self, local_id: u32) -> Result<super::stream::UdxStream> {
        tracing::debug!(local_id, "stream created");
        Ok(super::stream::UdxStream::new(local_id))
    }
}
