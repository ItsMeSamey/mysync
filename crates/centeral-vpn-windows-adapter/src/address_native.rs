//! Native IP Helper table access for the original Wintun adapter.
use super::Api;
use crate::address::{
    AddressBackend, AddressDad, AddressDadFailure, AddressSpec, CreateAddress, Readback,
};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    ptr,
};
use windows_sys::Win32::{
    Foundation::{ERROR_NOT_FOUND, ERROR_OBJECT_ALREADY_EXISTS, ERROR_SUCCESS},
    NetworkManagement::{
        IpHelper::{
            CreateUnicastIpAddressEntry, FreeMibTable, GetUnicastIpAddressEntry,
            GetUnicastIpAddressTable, InitializeUnicastIpAddressEntry, MIB_UNICASTIPADDRESS_ROW,
            MIB_UNICASTIPADDRESS_TABLE,
        },
        Ndis::NET_LUID_LH,
    },
    Networking::WinSock::{
        AF_INET, AF_INET6, IN_ADDR, IN_ADDR_0, IN6_ADDR, IN6_ADDR_0, IpDadStateDeprecated,
        IpDadStateDuplicate, IpDadStatePreferred, IpDadStateTentative, IpPrefixOriginManual,
        IpSuffixOriginManual, SOCKADDR_IN, SOCKADDR_IN6, SOCKADDR_INET,
    },
};

// Bound work in the helper even when the local address table is unusually large.
const MAX_TABLE_ROWS: usize = 65_536;

fn template(spec: AddressSpec) -> MIB_UNICASTIPADDRESS_ROW {
    let mut row = MIB_UNICASTIPADDRESS_ROW::default();
    // SAFETY: the initialized typed row is writable for the entire call.
    unsafe { InitializeUnicastIpAddressEntry(&mut row) };
    // Key by the exact retained original LUID; never fall back to an index.
    row.InterfaceLuid = NET_LUID_LH {
        Value: spec.adapter.interface_luid().get(),
    };
    row.InterfaceIndex = 0;
    let mut address = SOCKADDR_INET::default();
    match spec.address {
        IpAddr::V4(ipv4) => {
            // The u32's memory bytes must hold IPv4 in network order.
            address.Ipv4 = SOCKADDR_IN {
                sin_family: AF_INET,
                sin_addr: IN_ADDR {
                    S_un: IN_ADDR_0 {
                        S_addr: u32::from_ne_bytes(ipv4.octets()),
                    },
                },
                ..Default::default()
            };
        }
        IpAddr::V6(ipv6) => {
            // The validated SDK lease excludes link-local IPv6, so scope is zero.
            address.Ipv6 = SOCKADDR_IN6 {
                sin6_family: AF_INET6,
                sin6_addr: IN6_ADDR {
                    u: IN6_ADDR_0 {
                        Byte: ipv6.octets(),
                    },
                },
                ..Default::default()
            };
        }
    }
    row.Address = address;
    row
}

fn address_of(address: &SOCKADDR_INET) -> Option<IpAddr> {
    // SAFETY: family is the common first member in both initialized variants.
    match unsafe { address.si_family } {
        // SAFETY: the discriminant identifies the IPv4 variant.
        AF_INET => {
            Some(Ipv4Addr::from(unsafe { address.Ipv4.sin_addr.S_un.S_addr }.to_ne_bytes()).into())
        }
        // SAFETY: the discriminant identifies the IPv6 variant.
        AF_INET6 => Some(Ipv6Addr::from(unsafe { address.Ipv6.sin6_addr.u.Byte }).into()),
        _ => None,
    }
}

struct AddressTable(*mut MIB_UNICASTIPADDRESS_TABLE);

impl Drop for AddressTable {
    fn drop(&mut self) {
        // SAFETY: this owner holds exactly one original IP Helper allocation.
        unsafe { FreeMibTable(self.0.cast()) };
    }
}

impl AddressBackend for Api {
    fn read_address(&self, spec: AddressSpec) -> io::Result<Readback> {
        let mut row = template(spec);
        // SAFETY: fully initialized query key and writable storage for the call.
        match unsafe { GetUnicastIpAddressEntry(&mut row) } {
            ERROR_NOT_FOUND => return Ok(Readback::Absent),
            ERROR_SUCCESS => {}
            error => return Err(io::Error::from_raw_os_error(error as i32)),
        }
        if address_of(&row.Address) != Some(spec.address)
            // SAFETY: a successful query initialized the returned LUID union.
            || unsafe { row.InterfaceLuid.Value } != spec.adapter.interface_luid().get()
            || row.OnLinkPrefixLength != spec.prefix()
            || row.PrefixOrigin != IpPrefixOriginManual || row.SuffixOrigin != IpSuffixOriginManual
        {
            return Ok(Readback::Other);
        }
        let dad = if row.DadState == IpDadStateTentative {
            Ok(AddressDad::Tentative)
        } else if row.DadState == IpDadStatePreferred {
            Ok(AddressDad::Preferred)
        } else if row.DadState == IpDadStateDuplicate {
            Err(AddressDadFailure::Duplicate)
        } else if row.DadState == IpDadStateDeprecated {
            Err(AddressDadFailure::Deprecated)
        } else {
            Err(AddressDadFailure::Invalid)
        };
        Ok(Readback::Exact {
            stamp: row.CreationTimeStamp,
            dad,
            skip_as_source: row.SkipAsSource,
            valid_seconds: row.ValidLifetime,
            preferred_seconds: row.PreferredLifetime,
        })
    }

    fn foreign_address_exists(&self, spec: AddressSpec) -> io::Result<bool> {
        let mut table = ptr::null_mut();
        let family = if spec.address.is_ipv4() {
            AF_INET
        } else {
            AF_INET6
        };
        // SAFETY: the API receives one writable pointer for its owned output.
        match unsafe { GetUnicastIpAddressTable(family, &mut table) } {
            ERROR_NOT_FOUND => return Ok(false),
            ERROR_SUCCESS if !table.is_null() => {}
            ERROR_SUCCESS => return Err(io::ErrorKind::InvalidData.into()),
            error => return Err(io::Error::from_raw_os_error(error as i32)),
        }
        let table = AddressTable(table);
        // SAFETY: success returned a valid populated header.
        let count = unsafe { (*table.0).NumEntries as usize };
        if count > MAX_TABLE_ROWS {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // SAFETY: IP Helper owns `count` contiguous padded C-layout rows after
        // the header and the allocation outlives every read in this loop.
        let rows = unsafe {
            std::slice::from_raw_parts(
                ptr::addr_of!((*table.0).Table).cast::<MIB_UNICASTIPADDRESS_ROW>(),
                count,
            )
        };
        for row in rows {
            let address = address_of(&row.Address).ok_or(io::ErrorKind::InvalidData)?;
            if address.is_ipv4() != spec.address.is_ipv4() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            // SAFETY: the populated row's LUID union contains its numeric key.
            if address == spec.address
                && unsafe { row.InterfaceLuid.Value } != spec.adapter.interface_luid().get()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn create_address(&self, spec: AddressSpec, valid_seconds: u32) -> CreateAddress {
        let mut row = template(spec);
        row.OnLinkPrefixLength = spec.prefix();
        row.PrefixOrigin = IpPrefixOriginManual;
        row.SuffixOrigin = IpSuffixOriginManual;
        row.ValidLifetime = valid_seconds;
        row.PreferredLifetime = valid_seconds;
        row.SkipAsSource = spec.skip_as_source();
        // Explicit tentative state requests normal DAD. Preferred would opt
        // into optimistic DAD on supported Windows releases.
        row.DadState = IpDadStateTentative;
        // SAFETY: the exact original adapter was revalidated; row contains a
        // fully initialized family and address, with finite bounded lifetimes.
        match unsafe { CreateUnicastIpAddressEntry(&row) } {
            ERROR_SUCCESS => CreateAddress::Created,
            ERROR_OBJECT_ALREADY_EXISTS => CreateAddress::Collision,
            error => CreateAddress::Failed(io::Error::from_raw_os_error(error as i32)),
        }
    }
}
