//! IPv4 IP Helper inventory, create-only mutation, and pointwise observation.
use super::{Api, guid_bytes};
use crate::AdapterIdentity;
use crate::route::{
    CreateDefault, EffectiveIpv4Default, Ipv4DefaultRow, Ipv4DefaultSpec, Ipv4InterfaceMetric,
    RouteBackend,
};
use std::{io, net::Ipv4Addr, num::NonZeroU64, ptr};
use windows_sys::Win32::{
    Foundation::{ERROR_OBJECT_ALREADY_EXISTS, ERROR_SUCCESS},
    NetworkManagement::{
        IpHelper::{
            CreateIpForwardEntry2, FreeMibTable, GetBestInterfaceEx, GetBestRoute, GetBestRoute2,
            GetIfEntry2, GetIpForwardEntry2, GetIpForwardTable2, GetIpInterfaceEntry,
            IP_ADDRESS_PREFIX, InitializeIpForwardEntry, MIB_IF_ROW2, MIB_IPFORWARD_ROW2,
            MIB_IPFORWARD_TABLE2, MIB_IPFORWARDROW, MIB_IPINTERFACE_ROW, SetIpInterfaceEntry,
        },
        Ndis::NET_LUID_LH,
    },
    Networking::WinSock::{
        AF_INET, IN_ADDR, IN_ADDR_0, MIB_IPPROTO_NETMGMT, NlroManual, SOCKADDR_IN, SOCKADDR_INET,
    },
};

// Includes non-default rows because native allocation contains the full table.
const MAX_IPV4_ROUTES: usize = 65_536;

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "original IPv4 default route is unverified",
    )
}

fn status(code: u32) -> io::Result<()> {
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32))
    }
}

fn ipv4_socket(ip: Ipv4Addr) -> SOCKADDR_INET {
    SOCKADDR_INET {
        Ipv4: SOCKADDR_IN {
            sin_family: AF_INET,
            sin_addr: IN_ADDR {
                S_un: IN_ADDR_0 {
                    S_addr: u32::from_ne_bytes(ip.octets()),
                },
            },
            ..Default::default()
        },
    }
}

fn ipv4_from_socket(address: &SOCKADDR_INET) -> io::Result<Ipv4Addr> {
    // SAFETY: the discriminator is the common first member of both variants.
    if unsafe { address.si_family } != AF_INET {
        return Err(invalid());
    }
    // SAFETY: the initialized native family is IPv4. Its network address bytes
    // are in network order in memory, regardless of host endianness.
    Ok(Ipv4Addr::from(
        unsafe { address.Ipv4.sin_addr.S_un.S_addr }.to_ne_bytes(),
    ))
}

fn route_key(adapter: AdapterIdentity) -> MIB_IPFORWARD_ROW2 {
    MIB_IPFORWARD_ROW2 {
        InterfaceLuid: NET_LUID_LH {
            Value: adapter.interface_luid().get(),
        },
        DestinationPrefix: IP_ADDRESS_PREFIX {
            Prefix: ipv4_socket(Ipv4Addr::UNSPECIFIED),
            PrefixLength: 0,
        },
        NextHop: ipv4_socket(Ipv4Addr::UNSPECIFIED),
        ..Default::default()
    }
}

fn route_template(spec: Ipv4DefaultSpec) -> MIB_IPFORWARD_ROW2 {
    let mut row = MIB_IPFORWARD_ROW2::default();
    // SAFETY: a fresh native row is writable through this synchronous call.
    unsafe { InitializeIpForwardEntry(&mut row) };
    let key = route_key(spec.adapter);
    row.InterfaceLuid = key.InterfaceLuid;
    row.InterfaceIndex = 0;
    row.DestinationPrefix = key.DestinationPrefix;
    row.NextHop = key.NextHop;
    row.SitePrefixLength = 0;
    row.Protocol = MIB_IPPROTO_NETMGMT;
    row.Origin = NlroManual;
    row.Metric = spec.metric;
    row.ValidLifetime = spec.lifetime_seconds;
    row.PreferredLifetime = spec.lifetime_seconds;
    row.Loopback = false;
    row.AutoconfigureAddress = false;
    row.Publish = false;
    row.Immortal = false;
    row
}

fn default_row(row: &MIB_IPFORWARD_ROW2) -> io::Result<Ipv4DefaultRow> {
    if row.DestinationPrefix.PrefixLength != 0
        || !ipv4_from_socket(&row.DestinationPrefix.Prefix)?.is_unspecified()
        || row.InterfaceIndex == 0
    {
        return Err(invalid());
    }
    // SAFETY: read the scalar representation of the returned native LUID.
    let luid = NonZeroU64::new(unsafe { row.InterfaceLuid.Value }).ok_or_else(invalid)?;
    Ok(Ipv4DefaultRow {
        luid,
        interface_index: row.InterfaceIndex,
        next_hop: ipv4_from_socket(&row.NextHop)?,
        metric: row.Metric,
        protocol: u32::try_from(row.Protocol).map_err(|_| invalid())?,
        valid_lifetime: row.ValidLifetime,
        preferred_lifetime: row.PreferredLifetime,
    })
}

fn exact_default(
    row: &MIB_IPFORWARD_ROW2,
    spec: Ipv4DefaultSpec,
    index: u32,
) -> io::Result<Ipv4DefaultRow> {
    let decoded = default_row(row)?;
    if decoded.luid != spec.adapter.interface_luid()
        || decoded.interface_index != index
        || !decoded.next_hop.is_unspecified()
        || decoded.metric != spec.metric
        || row.Protocol != MIB_IPPROTO_NETMGMT
        || row.Origin != NlroManual
        || row.SitePrefixLength != 0
        || row.Loopback
        || row.AutoconfigureAddress
        || row.Publish
        || row.Immortal
        || decoded.valid_lifetime == 0
        || decoded.valid_lifetime > spec.lifetime_seconds
        || decoded.preferred_lifetime == 0
        || decoded.preferred_lifetime > decoded.valid_lifetime
    {
        return Err(invalid());
    }
    Ok(decoded)
}

fn original_index(adapter: AdapterIdentity) -> io::Result<u32> {
    let mut row = MIB_IF_ROW2 {
        InterfaceLuid: NET_LUID_LH {
            Value: adapter.interface_luid().get(),
        },
        ..Default::default()
    };
    // SAFETY: initialized query key and writable output remain live.
    status(unsafe { GetIfEntry2(&mut row) })?;
    // SAFETY: successfully populated LUID is an initialized scalar union.
    if unsafe { row.InterfaceLuid.Value } != adapter.interface_luid().get()
        || guid_bytes(&row.InterfaceGuid) != adapter.interface_guid()
        || row.InterfaceIndex == 0
    {
        return Err(invalid());
    }
    Ok(row.InterfaceIndex)
}

fn interface_row(luid: NonZeroU64, index: u32) -> io::Result<MIB_IPINTERFACE_ROW> {
    let mut row = MIB_IPINTERFACE_ROW {
        Family: AF_INET,
        InterfaceLuid: NET_LUID_LH { Value: luid.get() },
        ..Default::default()
    };
    // SAFETY: initialized AF_INET/LUID key and writable original row.
    status(unsafe { GetIpInterfaceEntry(&mut row) })?;
    // SAFETY: successfully populated LUID is an initialized scalar union.
    if unsafe { row.InterfaceLuid.Value } != luid.get()
        || row.InterfaceIndex != index
        || row.Family != AF_INET
    {
        return Err(invalid());
    }
    Ok(row)
}

fn observe_global(sample: Ipv4Addr, destination: &SOCKADDR_INET, index: u32) -> io::Result<()> {
    let mut selected = 0;
    // SAFETY: AF_INET input begins with a sockaddr header and remains borrowed.
    status(unsafe { GetBestInterfaceEx(ptr::from_ref(destination).cast(), &mut selected) })?;
    if selected != index {
        return Err(invalid());
    }
    let mut route = MIB_IPFORWARDROW::default();
    // SAFETY: legacy IPv4 API takes destination bytes in network order and a
    // zero source to avoid steering selection to the original interface.
    status(unsafe { GetBestRoute(u32::from_ne_bytes(sample.octets()), 0, &mut route) })?;
    if route.dwForwardIfIndex != index
        || route.dwForwardDest != 0
        || route.dwForwardMask != 0
        || route.dwForwardNextHop != 0
    {
        return Err(invalid());
    }
    Ok(())
}

struct ForwardTable(*mut MIB_IPFORWARD_TABLE2);

impl Drop for ForwardTable {
    fn drop(&mut self) {
        // SAFETY: owns exactly one allocation returned on successful enumeration.
        unsafe { FreeMibTable(self.0.cast()) };
    }
}

impl RouteBackend for Api {
    fn original_ipv4_metric(&self, adapter: AdapterIdentity) -> io::Result<Ipv4InterfaceMetric> {
        let index = original_index(adapter)?;
        let row = interface_row(adapter.interface_luid(), index)?;
        if original_index(adapter)? != index {
            return Err(invalid());
        }
        Ok(Ipv4InterfaceMetric {
            automatic: row.UseAutomaticMetric,
            value: row.Metric,
        })
    }

    fn foreign_default_metric(&self, route: Ipv4DefaultRow) -> io::Result<u32> {
        interface_row(route.luid, route.interface_index).map(|row| row.Metric)
    }

    fn set_original_ipv4_metric(
        &self,
        adapter: AdapterIdentity,
        expected: Ipv4InterfaceMetric,
        manual: u32,
        current: &impl Fn() -> bool,
    ) -> io::Result<()> {
        let index = original_index(adapter)?;
        // Get-to-Set preserves the unrelated writable interface fields. Only
        // the retained, freshly created Wintun IPv4 interface can reach here.
        let mut row = interface_row(adapter.interface_luid(), index)?;
        if row.UseAutomaticMetric != expected.automatic
            || row.Metric != expected.value
            || row.SitePrefixLength != 0
            || original_index(adapter)? != index
            || !current()
        {
            return Err(invalid());
        }
        row.UseAutomaticMetric = false;
        row.Metric = manual;
        // SAFETY: writable original AF_INET row, with the exact LUID and index.
        status(unsafe { SetIpInterfaceEntry(&mut row) })?;
        if original_index(adapter)? != index {
            return Err(invalid());
        }
        let actual = interface_row(adapter.interface_luid(), index)?;
        if actual.UseAutomaticMetric || actual.Metric != manual {
            return Err(invalid());
        }
        Ok(())
    }

    fn ipv4_default_rows(&self) -> io::Result<Vec<Ipv4DefaultRow>> {
        let mut table = ptr::null_mut();
        // SAFETY: IP Helper owns the allocation and receives writable pointer storage.
        status(unsafe { GetIpForwardTable2(AF_INET, &mut table) })?;
        if table.is_null() {
            return Err(invalid());
        }
        let table = ForwardTable(table);
        // SAFETY: the successful API call initialized the header and tail rows.
        let count = unsafe { (*table.0).NumEntries } as usize;
        if count > MAX_IPV4_ROUTES {
            return Err(invalid());
        }
        // SAFETY: use the ABI-aligned tail field, retaining the allocation guard.
        let first = unsafe { ptr::addr_of!((*table.0).Table) }.cast::<MIB_IPFORWARD_ROW2>();
        let mut defaults = Vec::new();
        for index in 0..count {
            // SAFETY: ordinal is below the returned bounded row count.
            let row = unsafe { &*first.add(index) };
            if row.DestinationPrefix.PrefixLength == 0 {
                defaults.push(default_row(row)?);
            }
        }
        Ok(defaults)
    }

    fn create_ipv4_default(
        &self,
        spec: Ipv4DefaultSpec,
        current: &impl Fn() -> Option<u32>,
    ) -> CreateDefault {
        if spec.lifetime_seconds == 0
            || spec.lifetime_seconds == u32::MAX
            || spec.metric == u32::MAX
        {
            return CreateDefault::Uncertain(invalid());
        }
        let mut row = route_template(spec);
        if let Err(error) = original_index(spec.adapter) {
            return CreateDefault::Uncertain(error);
        }
        let Some(remaining) = current().filter(|seconds| *seconds > 0) else {
            return CreateDefault::Uncertain(io::ErrorKind::Interrupted.into());
        };
        row.ValidLifetime = row.ValidLifetime.min(remaining);
        row.PreferredLifetime = row.ValidLifetime;
        // The original owner retains failure after this entry. There is no
        // Set, Delete, or interface metric mutation in this backend.
        // SAFETY: initialized IPv4 default keyed only by the original LUID.
        match unsafe { CreateIpForwardEntry2(&row) } {
            ERROR_SUCCESS => CreateDefault::Created,
            ERROR_OBJECT_ALREADY_EXISTS => CreateDefault::Duplicate,
            code => CreateDefault::Uncertain(io::Error::from_raw_os_error(code as i32)),
        }
    }

    fn observe_ipv4_default(&self, spec: Ipv4DefaultSpec) -> io::Result<EffectiveIpv4Default> {
        let index = original_index(spec.adapter)?;
        let destination = ipv4_socket(spec.sample);
        observe_global(spec.sample, &destination, index)?;
        let mut addressed = route_key(spec.adapter);
        // SAFETY: this is a writable key for precisely the on-link IPv4 default.
        status(unsafe { GetIpForwardEntry2(&mut addressed) })?;
        let row = exact_default(&addressed, spec, index)?;
        let luid = NET_LUID_LH {
            Value: spec.adapter.interface_luid().get(),
        };
        let mut best = MIB_IPFORWARD_ROW2::default();
        let mut source = SOCKADDR_INET::default();
        // SAFETY: exact nonzero original LUID; source omitted so Windows chooses
        // it. Both output objects are live. This lookup is interface-scoped.
        status(unsafe {
            GetBestRoute2(
                &luid,
                0,
                ptr::null(),
                &destination,
                0,
                &mut best,
                &mut source,
            )
        })?;
        exact_default(&best, spec, index)?;
        let source = ipv4_from_socket(&source)?;
        if source != spec.source {
            return Err(invalid());
        }
        let interface_metric = interface_row(spec.adapter.interface_luid(), index)?.Metric;
        interface_metric
            .checked_add(row.metric)
            .ok_or_else(invalid)?;
        observe_global(spec.sample, &destination, index)?;
        if original_index(spec.adapter)? != index {
            return Err(invalid());
        }
        Ok(EffectiveIpv4Default {
            row,
            source,
            interface_metric,
        })
    }
}
