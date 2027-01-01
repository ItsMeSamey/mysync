use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::sync::mpsc;

use crate::error::Result;

/// Address family selector matching `udx-native`'s `lookup(..., { family })`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
#[repr(u8)]
pub enum IpFamily {
    /// Accept either IPv4 or IPv6.
    #[default]
    Any = 0,
    /// IPv4 only.
    Ipv4 = 4,
    /// IPv6 only.
    Ipv6 = 6,
}

impl IpFamily {
    /// Return the JavaScript-compatible numeric family value (`0`, `4`, or `6`).
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub(super) fn matches(self, addr: IpAddr) -> bool {
        match self {
            Self::Any => true,
            Self::Ipv4 => addr.is_ipv4(),
            Self::Ipv6 => addr.is_ipv6(),
        }
    }
}

/// Result of a DNS/IP lookup.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct LookupResult {
    /// Resolved IP address.
    pub host: IpAddr,
    /// Address family of [`Self::host`].
    pub family: IpFamily,
}

/// One host network-interface address.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct NetworkInterface {
    /// Operating-system interface name.
    pub name: String,
    /// Interface address.
    pub address: IpAddr,
    /// Interface netmask.
    pub netmask: IpAddr,
    /// Address family.
    pub family: IpFamily,
    /// Whether this address is loopback/internal.
    pub internal: bool,
    /// OS interface index when available.
    pub index: Option<u32>,
}

/// Polling network-interface change watcher.
///
/// `udx-native` receives native interface events through libuv. The pure-Rust
/// implementation snapshots the same interface state and polls at a bounded
/// interval; it only emits when the normalized set actually changes. Dropping
/// or destroying the watcher aborts its task immediately.
pub struct NetworkInterfacesWatcher {
    current: Arc<RwLock<Vec<NetworkInterface>>>,
    rx: mpsc::Receiver<Vec<NetworkInterface>>,
    watching: Arc<AtomicBool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl NetworkInterfacesWatcher {
    pub(crate) fn new(poll_interval: Duration) -> Result<Self> {
        let initial = network_interfaces()?;
        let current = Arc::new(RwLock::new(initial.clone()));
        let task_current = Arc::clone(&current);
        let watching = Arc::new(AtomicBool::new(true));
        let task_watching = Arc::clone(&watching);
        let (tx, rx) = mpsc::channel(8);
        let task = tokio::spawn(async move {
            let mut previous = initial;
            let mut interval = tokio::time::interval(poll_interval.max(Duration::from_millis(50)));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // The constructor already captured the initial snapshot.
            interval.tick().await;
            loop {
                interval.tick().await;
                if !task_watching.load(Ordering::Acquire) {
                    continue;
                }
                let Ok(next) = network_interfaces() else {
                    continue;
                };
                if next == previous {
                    continue;
                }
                previous = next.clone();
                *task_current.write().unwrap_or_else(|e| e.into_inner()) = next.clone();
                match tx.try_send(next) {
                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                }
            }
        });
        Ok(Self {
            current,
            rx,
            watching,
            task: Some(task),
        })
    }

    /// Return the most recent normalized interface snapshot.
    pub fn interfaces(&self) -> Vec<NetworkInterface> {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Wait for the next changed interface snapshot.
    pub async fn changed(&mut self) -> Option<Vec<NetworkInterface>> {
        self.rx.recv().await
    }

    /// Try to receive a changed interface snapshot without waiting.
    pub fn try_changed(
        &mut self,
    ) -> std::result::Result<Vec<NetworkInterface>, mpsc::error::TryRecvError> {
        self.rx.try_recv()
    }

    /// Start or resume watching after [`Self::unwatch`]. Calling this while
    /// already watching is harmless.
    pub fn watch(&mut self) {
        if self.task.as_ref().is_some_and(|task| !task.is_finished()) {
            self.watching.store(true, Ordering::Release);
        }
    }

    /// Pause change notifications without destroying the watcher.
    pub fn unwatch(&mut self) {
        self.watching.store(false, Ordering::Release);
    }

    /// Permanently destroy the watcher. Calling this more than once is harmless.
    pub fn destroy(&mut self) {
        self.watching.store(false, Ordering::Release);
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.rx.close();
    }

    /// Whether change watching is currently enabled.
    pub fn watching(&self) -> bool {
        self.watching.load(Ordering::Acquire)
            && self.task.as_ref().is_some_and(|task| !task.is_finished())
    }
}

impl Drop for NetworkInterfacesWatcher {
    fn drop(&mut self) {
        self.destroy();
    }
}

/// Return true when `host` is a strict IPv4 literal.
pub fn is_ipv4(host: &str) -> bool {
    host.parse::<Ipv4Addr>().is_ok()
}

/// Return true when `host` is an IPv6 literal. Scope-zone suffixes accepted by
/// `udx-native` (for example `fe80::1%eth0`) are accepted too.
pub fn is_ipv6(host: &str) -> bool {
    let (address, zone) = match host.split_once('%') {
        Some((address, zone)) => (address, Some(zone)),
        None => (host, None),
    };
    if address.parse::<Ipv6Addr>().is_err() {
        return false;
    }
    match zone {
        None => true,
        Some(zone) => {
            !zone.is_empty()
                && zone
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b':'))
        }
    }
}

/// Return `4`, `6`, or `0`, matching `udx-native`'s `UDX.isIP()`.
pub fn is_ip(host: &str) -> u8 {
    if is_ipv4(host) {
        4
    } else if is_ipv6(host) {
        6
    } else {
        0
    }
}

/// Snapshot host network interfaces in a stable order.
pub fn network_interfaces() -> Result<Vec<NetworkInterface>> {
    let mut interfaces = if_addrs::get_if_addrs()?
        .into_iter()
        .map(|interface| match interface.addr {
            if_addrs::IfAddr::V4(address) => NetworkInterface {
                name: interface.name,
                address: IpAddr::V4(address.ip),
                netmask: IpAddr::V4(address.netmask),
                family: IpFamily::Ipv4,
                internal: address.ip.is_loopback(),
                index: interface.index,
            },
            if_addrs::IfAddr::V6(address) => NetworkInterface {
                name: interface.name,
                address: IpAddr::V6(address.ip),
                netmask: IpAddr::V6(address.netmask),
                family: IpFamily::Ipv6,
                internal: address.ip.is_loopback(),
                index: interface.index,
            },
        })
        .collect::<Vec<_>>();
    interfaces.sort_by(network_interface_order);
    Ok(interfaces)
}

// Preserve the existing textual IP ordering exactly. Most comparisons resolve
// on interface name or family, before either IP string needs to be allocated.
fn network_interface_order(left: &NetworkInterface, right: &NetworkInterface) -> std::cmp::Ordering {
    left.name.cmp(&right.name)
        .then_with(|| left.family.as_u8().cmp(&right.family.as_u8()))
        .then_with(|| left.address.to_string().cmp(&right.address.to_string()))
}

#[cfg(test)]
mod interface_order_tests {
    use super::*;

    fn fixture(name: &str, address: &str, index: u32) -> NetworkInterface {
        let address: IpAddr = address.parse().unwrap();
        let family = if address.is_ipv4() { IpFamily::Ipv4 } else { IpFamily::Ipv6 };
        let netmask = if address.is_ipv4() { "255.255.255.0" } else { "ffff:ffff:ffff:ffff::" };
        NetworkInterface { name: name.into(), address, netmask: netmask.parse().unwrap(), family,
            internal: address.is_loopback(), index: Some(index) }
    }

    #[test]
    fn lazy_network_order_matches_original_textual_stable_sort() {
        let rows = vec![fixture("wlan0", "2001:db8::2", 1), fixture("eth0", "10.0.0.2", 2),
            fixture("eth0", "2001:db8::10", 3), fixture("eth0", "10.0.0.10", 4),
            fixture("lo", "::1", 5), fixture("wlan0", "192.168.0.2", 6),
            fixture("eth0", "2001:db8::2", 7), fixture("eth0", "10.0.0.2", 8),
            fixture("eth1", "10.0.0.2", 9), fixture("wlan0", "::ffff:192.0.2.1", 10),
            fixture("eth0", "0.0.0.0", 11), fixture("lo", "127.0.0.1", 12)];
        let original = |left: &NetworkInterface, right: &NetworkInterface| {
            (&left.name, left.family.as_u8(), left.address.to_string()).cmp(&(
                &right.name, right.family.as_u8(), right.address.to_string()))
        };
        for left in &rows { for right in &rows {
            assert_eq!(network_interface_order(left, right), original(left, right));
        }}
        for rotate in 0..rows.len() { for reverse in [false, true] {
            let mut actual = rows.clone(); actual.rotate_left(rotate);
            if reverse { actual.reverse(); }
            let mut expected = actual.clone(); expected.sort_by(original);
            actual.sort_by(network_interface_order);
            assert_eq!(actual, expected); // includes original stable order of equal sort keys
        }}
    }
}
