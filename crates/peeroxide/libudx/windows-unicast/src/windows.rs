//! Safe bindings for a borrowed original Winsock socket and IP Helper queries.

#[path = "dns_settings.rs"]
mod dns_settings;

use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    os::windows::io::{AsRawSocket, BorrowedSocket},
    ptr,
};
use windows_sys::Win32::{
    NetworkManagement::{
        IpHelper::{
            GetBestInterfaceEx, GetBestRoute2, GetIfEntry2, MIB_IF_ROW2, MIB_IPFORWARD_ROW2,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::WinSock::{
        AF_INET, AF_INET6, IN_ADDR, IN_ADDR_0, IN6_ADDR, IN6_ADDR_0, IP_UNICAST_IF, IPPROTO_IP,
        IPPROTO_IPV6, IPV6_UNICAST_IF, SOCKADDR_IN, SOCKADDR_IN6, SOCKADDR_IN6_0, SOCKADDR_INET,
        SOCKET_ERROR, WSAGetLastError, getsockopt, setsockopt,
    },
};

#[derive(Clone, Copy)]
pub enum Family {
    V4,
    V6,
}

impl Family {
    fn option(self) -> (i32, i32) {
        match self {
            Self::V4 => (IPPROTO_IP, IP_UNICAST_IF),
            Self::V6 => (IPPROTO_IPV6, IPV6_UNICAST_IF),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Path {
    pub index: u32,
    luid: u64,
    guid: u128,
    next_hop: IpAddr,
}

pub fn get(socket: BorrowedSocket<'_>, family: Family) -> io::Result<u32> {
    let (level, option) = family.option();
    let mut value = 0_u32;
    let mut len = size_of::<u32>() as i32;
    // SAFETY: the borrowed socket stays alive and the DWORD output/length are writable.
    let status = unsafe {
        getsockopt(
            socket.as_raw_socket() as usize,
            level,
            option,
            (&raw mut value).cast(),
            &mut len,
        )
    };
    if status == SOCKET_ERROR {
        return Err(winsock_error());
    }
    if len as usize != size_of::<u32>() {
        return Err(io::Error::other(
            "Winsock returned an unexpected interface option size",
        ));
    }
    // Both getsockopt options return host order.
    Ok(value)
}

pub fn set(socket: BorrowedSocket<'_>, family: Family, index: u32) -> io::Result<()> {
    let (level, option) = family.option();
    let value = match family {
        Family::V4 if index > 0x00ff_ffff => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "IPv4 interface index exceeds Winsock's 24-bit range",
            ));
        }
        Family::V4 => index.to_be(),
        Family::V6 => index,
    };
    // SAFETY: the borrowed socket stays alive and the DWORD input is readable.
    let status = unsafe {
        setsockopt(
            socket.as_raw_socket() as usize,
            level,
            option,
            (&raw const value).cast(),
            size_of::<u32>() as i32,
        )
    };
    if status == SOCKET_ERROR {
        Err(winsock_error())
    } else {
        Ok(())
    }
}

impl Path {
    /// Sample the current pre-route path and verify that its interface is up and physical.
    pub fn lookup(local: SocketAddr, peer: SocketAddr) -> io::Result<Self> {
        let source = sockaddr(local);
        let source = if local.ip().is_unspecified() {
            ptr::null()
        } else {
            &raw const source
        };
        let peer = sockaddr(peer);
        let mut index = 0;
        let mut row = MIB_IPFORWARD_ROW2::default();
        let mut best_source = SOCKADDR_INET::default();
        // SAFETY: peer starts with the appropriate initialized socket-address layout.
        status(unsafe { GetBestInterfaceEx((&raw const peer).cast(), &mut index) })?;
        if index == 0 {
            return Err(io::Error::other(
                "Windows reported an unspecified route interface",
            ));
        }
        // SAFETY: the addresses, when supplied, are readable and the outputs are writable.
        status(unsafe {
            GetBestRoute2(
                ptr::null(),
                index,
                source,
                &peer,
                0,
                &mut row,
                &mut best_source,
            )
        })?;
        // SAFETY: NET_LUID_LH::Value is its raw integer representation.
        let luid = unsafe { row.InterfaceLuid.Value };
        let interface = interface(index)?;
        let guid = guid_value(interface.InterfaceGuid);
        let path = Self {
            index,
            luid,
            guid,
            next_hop: ip_address(&row.NextHop)?,
        };
        if path.next_hop.is_ipv4() != local.is_ipv4()
            || (!local.ip().is_unspecified() && ip_address(&best_source)? != local.ip())
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Windows route does not match the original socket family or source",
            ));
        }
        // SAFETY: NET_LUID_LH::Value is its raw integer representation.
        let current_luid = unsafe { interface.InterfaceLuid.Value };
        // HardwareInterface is bit zero of the documented byte bitfield.
        if row.InterfaceIndex != index
            || luid == 0
            || guid == 0
            || current_luid != luid
            || row.Loopback
            || interface.OperStatus != IfOperStatusUp
            || interface.InterfaceAndOperStatusFlags._bitfield & 1 == 0
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "a live physical unicast route was not verified",
            ));
        }
        Ok(path)
    }

    /// Query the route restricted to the pinned physical interface. Tunnel default
    /// route changes do not select a different adapter for this original socket.
    pub fn still_routes(self, local: SocketAddr, peer: SocketAddr) -> io::Result<bool> {
        if local.is_ipv4() != peer.is_ipv4() || !self.interface_is_original()? {
            return Ok(false);
        }
        let interface = interface(self.index)?;
        if interface.OperStatus != IfOperStatusUp
            || interface.InterfaceAndOperStatusFlags._bitfield & 1 == 0
        {
            return Ok(false);
        }
        let local_addr = sockaddr(local);
        let source = if local.ip().is_unspecified() {
            ptr::null()
        } else {
            &raw const local_addr
        };
        let dest = sockaddr(peer);
        let mut row = MIB_IPFORWARD_ROW2::default();
        let mut best_source = SOCKADDR_INET::default();
        // SAFETY: IP Helper reads initialized socket-address records and writes our owned outputs.
        status(unsafe {
            GetBestRoute2(
                ptr::null(),
                self.index,
                source,
                &dest,
                0,
                &mut row,
                &mut best_source,
            )
        })?;
        Ok(row.InterfaceIndex == self.index
            && unsafe { row.InterfaceLuid.Value } == self.luid
            && !row.Loopback
            && ip_address(&row.NextHop)? == self.next_hop
            && (local.ip().is_unspecified() || ip_address(&best_source)? == local.ip())
            && self.interface_is_original()?)
    }
    pub fn same_adapter(self, other: Self) -> bool {
        self.luid == other.luid && self.guid == other.guid
    }
    pub fn interface_is_original(self) -> io::Result<bool> {
        let row = interface(self.index)?;
        // SAFETY: NET_LUID_LH::Value is its raw integer representation.
        Ok(unsafe { row.InterfaceLuid.Value } == self.luid
            && row.InterfaceIndex == self.index
            && guid_value(row.InterfaceGuid) == self.guid)
    }
}

fn guid_value(g: windows_sys::core::GUID) -> u128 {
    (u128::from(g.data1) << 96)
        | (u128::from(g.data2) << 80)
        | (u128::from(g.data3) << 64)
        | u128::from(u64::from_be_bytes(g.data4))
}

fn interface(index: u32) -> io::Result<MIB_IF_ROW2> {
    let mut row = MIB_IF_ROW2 {
        InterfaceIndex: index,
        ..Default::default()
    };
    // SAFETY: IP Helper reads the requested index and writes into the owned row.
    status(unsafe { GetIfEntry2(&mut row) })?;
    Ok(row)
}

fn status(code: u32) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

fn winsock_error() -> io::Error {
    // SAFETY: retrieves the calling thread's last Winsock error.
    io::Error::from_raw_os_error(unsafe { WSAGetLastError() })
}

fn sockaddr(addr: SocketAddr) -> SOCKADDR_INET {
    match addr {
        SocketAddr::V4(addr) => SOCKADDR_INET {
            Ipv4: SOCKADDR_IN {
                sin_family: AF_INET,
                sin_addr: IN_ADDR {
                    S_un: IN_ADDR_0 {
                        S_addr: u32::from_ne_bytes(addr.ip().octets()),
                    },
                },
                ..Default::default()
            },
        },
        SocketAddr::V6(addr) => SOCKADDR_INET {
            Ipv6: SOCKADDR_IN6 {
                sin6_family: AF_INET6,
                sin6_addr: IN6_ADDR {
                    u: IN6_ADDR_0 {
                        Byte: addr.ip().octets(),
                    },
                },
                Anonymous: SOCKADDR_IN6_0 {
                    sin6_scope_id: addr.scope_id(),
                },
                ..Default::default()
            },
        },
    }
}

fn ip_address(address: &SOCKADDR_INET) -> io::Result<IpAddr> {
    // SAFETY: si_family is the common prefix and identifies the initialized member.
    match unsafe { address.si_family } {
        AF_INET => {
            Ok(Ipv4Addr::from(unsafe { address.Ipv4.sin_addr.S_un.S_addr }.to_ne_bytes()).into())
        }
        AF_INET6 => Ok(Ipv6Addr::from(unsafe { address.Ipv6.sin6_addr.u.Byte }).into()),
        _ => Err(io::Error::other(
            "Windows returned an invalid next-hop address family",
        )),
    }
}

impl Path {
    /// Windows-configured IPv4 resolvers on this exact retained physical path.
    /// This is a settings read and performs no lookup or socket exchange.
    pub fn configured_ipv4_dns(self) -> io::Result<Vec<std::net::Ipv4Addr>> {
        use windows_sys::Win32::{
            Foundation::ERROR_BUFFER_OVERFLOW,
            NetworkManagement::IpHelper::{
                GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_MULTICAST, GAA_FLAG_SKIP_UNICAST,
                GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
            },
        };
        let stale = || io::Error::other("original physical adapter DNS settings unavailable");
        if !self.interface_is_original()? {
            return Err(stale());
        }
        let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_UNICAST;
        let mut size = 15_000u32;
        for _ in 0..3 {
            if size == 0 || size > 1024 * 1024 {
                return Err(stale());
            }
            let mut buffer = vec![
                IP_ADAPTER_ADDRESSES_LH::default();
                (size as usize).div_ceil(size_of::<IP_ADAPTER_ADDRESSES_LH>())
            ];
            let first = buffer.as_mut_ptr();
            // SAFETY: aligned caller allocation has at least size bytes, and size is writable.
            let result = unsafe {
                GetAdaptersAddresses(u32::from(AF_INET), flags, ptr::null(), first, &mut size)
            };
            if result == ERROR_BUFFER_OVERFLOW {
                continue;
            }
            status(result)?;
            let bounds = first as usize
                ..(first as usize + buffer.len() * size_of::<IP_ADAPTER_ADDRESSES_LH>());
            fn in_buffer<T>(ptr: *const T, bounds: &std::ops::Range<usize>) -> bool {
                let address = ptr as usize;
                address >= bounds.start
                    && address % std::mem::align_of::<T>() == 0
                    && address
                        .checked_add(size_of::<T>())
                        .is_some_and(|end| end <= bounds.end)
            }
            let mut cursor = first;
            for _ in 0..1024 {
                if cursor.is_null() {
                    break;
                }
                if !in_buffer(cursor, &bounds) {
                    return Err(stale());
                }
                // SAFETY: validated aligned row starts within the filled native buffer.
                let row = unsafe { &*cursor };
                // SAFETY: this is the layout of the returned IPv4 adapter length/index union.
                let identity = unsafe { row.Anonymous1.Anonymous };
                if (identity.Length as usize) < size_of::<IP_ADAPTER_ADDRESSES_LH>() {
                    return Err(stale());
                }
                // SAFETY: IP Helper initialized the locally unique interface identifier.
                if identity.IfIndex == self.index && unsafe { row.Luid.Value } == self.luid {
                    let mut dns = row.FirstDnsServerAddress;
                    let mut found = Vec::new();
                    for _ in 0..128 {
                        if dns.is_null() {
                            if self.interface_is_original()? {
                                return Ok(found);
                            }
                            return Err(stale());
                        }
                        if !in_buffer(dns, &bounds) {
                            return Err(stale());
                        }
                        // SAFETY: validated record within the live IP Helper allocation.
                        let entry = unsafe { &*dns };
                        let address = entry.Address.lpSockaddr.cast::<SOCKADDR_IN>();
                        if entry.Address.iSockaddrLength >= size_of::<SOCKADDR_IN>() as i32
                            && in_buffer(address, &bounds)
                        {
                            // SAFETY: first scalar is the family, checked prior to reading the IPv4 union.
                            if unsafe { (*address).sin_family } == AF_INET {
                                let ip = std::net::Ipv4Addr::from(
                                    unsafe { (*address).sin_addr.S_un.S_addr }.to_ne_bytes(),
                                );
                                if !ip.is_unspecified()
                                    && !ip.is_loopback()
                                    && !ip.is_multicast()
                                    && !ip.is_broadcast()
                                    && !found.contains(&ip)
                                {
                                    found.push(ip);
                                }
                            }
                        }
                        dns = entry.Next;
                    }
                    return Err(stale());
                }
                cursor = row.Next;
            }
            return Err(stale());
        }
        Err(stale())
    }
}
