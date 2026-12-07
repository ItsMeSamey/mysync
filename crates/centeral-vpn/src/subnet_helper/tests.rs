use super::{route_plan::*, spec::*};
use crate::ip_plan::OwnedLinkName;
use centeral_sdk::subnet::Ipv4Prefix;
use std::net::Ipv4Addr;

fn ip(s: &str) -> Ipv4Addr {
    s.parse().unwrap()
}
fn prefix(s: &str, bits: u8) -> Ipv4Prefix {
    Ipv4Prefix::new(ip(s), bits).unwrap()
}
fn link(index: u32, name: &str) -> OwnedLinkName {
    OwnedLinkName {
        index,
        name: name.into(),
    }
}
fn tun() -> OwnedLinkName {
    link(30, "tun30")
}
fn fields(role: Role) -> Fields {
    Fields {
        family: FAMILY.into(),
        allocation: [1; 16],
        role,
        account: [2; 32],
        local_device: [3; 32],
        remote_device: [4; 32],
        provider_instance: [5; 16],
        session: "owned-session".into(),
        generation: 1,
        local_address: ip(if role == Role::Consumer {
            "100.64.1.1"
        } else {
            "100.64.1.2"
        }),
        consumer_address: ip("100.64.1.1"),
        prefix: prefix("192.168.40.0", 24),
        mtu: MTU,
        grant_revision: 2,
        publication_revision: 3,
        expires_at_ms: 10_000,
        underlays: vec!["192.0.2.1".parse().unwrap()],
    }
}
fn route(p: Ipv4Prefix, kind: RouteKind, table: u32) -> RouteObservation {
    RouteObservation {
        prefix: p,
        link: link(2, "eth0"),
        table,
        kind,
        gateway: None,
        link_scope: true,
    }
}
fn observed(router: bool) -> Observation {
    let mut value = Observation {
        addresses: vec![],
        routes: vec![],
        underlays: vec![ip("203.0.113.7")],
        ordinary_policy_rules: true,
        ipv4_forwarding: false,
        egress: None,
    };
    value
        .routes
        .push(route(prefix("0.0.0.0", 0), RouteKind::Unicast, 254));
    if router {
        value.ipv4_forwarding = true;
        value.addresses.push(AddressObservation {
            address: ip("192.168.40.1"),
            link: link(2, "eth0"),
        });
        value.egress = Some(Egress {
            link: link(2, "eth0"),
            source: ip("192.168.40.1"),
        });
        value.routes.extend([
            route(prefix("192.168.40.0", 24), RouteKind::Unicast, 254),
            route(prefix("192.168.40.1", 32), RouteKind::Local, 255),
            route(prefix("192.168.40.255", 32), RouteKind::Broadcast, 255),
        ]);
    }
    value
}
fn checksum(p: &mut [u8]) {
    p[10] = 0;
    p[11] = 0;
    let mut sum = p[..20].as_chunks::<2>().0.iter().fold(0u32, |sum, pair| {
        sum + u32::from(u16::from_be_bytes([pair[0], pair[1]]))
    });
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    p[10..12].copy_from_slice(&(!(sum as u16)).to_be_bytes());
}
fn packet(source: Ipv4Addr, destination: Ipv4Addr) -> Vec<u8> {
    let mut p = vec![0; 20];
    p[0] = 0x45;
    p[2..4].copy_from_slice(&20u16.to_be_bytes());
    p[8] = 64;
    p[9] = 17;
    p[12..16].copy_from_slice(&source.octets());
    p[16..20].copy_from_slice(&destination.octets());
    checksum(&mut p);
    p
}
#[test]
fn explicit_family_role_and_exact_binding_roundtrip_without_authority() {
    for role in [Role::Consumer, Role::Router] {
        let spec = Spec::new(fields(role)).unwrap();
        assert_eq!(Spec::decode(&spec.encode().unwrap()).unwrap(), spec);
        assert!(spec.check_live(9_999).is_ok());
        assert!(spec.check_live(10_000).is_err());
        let mut wrong = fields(role);
        wrong.family = "CMH1".into();
        assert!(Spec::new(wrong).is_err());
        let mut wrong = fields(role);
        wrong.generation = 0;
        assert!(Spec::new(wrong).is_err());
        let mut wrong = fields(role);
        wrong.local_address = ip("192.168.40.1");
        assert!(Spec::new(wrong).is_err());
        let mut json = serde_json::to_value(fields(role)).unwrap();
        json["native_ready"] = true.into();
        assert!(Spec::decode(&serde_json::to_vec(&json).unwrap()).is_err());
    }
    let mut wrong = fields(Role::Router);
    wrong.local_address = wrong.consumer_address;
    assert!(Spec::new(wrong).is_err());
    let mut wrong = fields(Role::Consumer);
    wrong.prefix = prefix("0.0.0.0", 0);
    assert!(Spec::new(wrong).is_err());
    assert!(Spec::decode(&vec![0; 4097]).is_err());
}
#[test]
fn packet_filter_preserves_both_directions_and_network_broadcast_exclusions() {
    let spec = Spec::new(fields(Role::Consumer)).unwrap();
    let outbound = packet(ip("100.64.1.1"), ip("192.168.40.7"));
    let inbound = packet(ip("192.168.40.7"), ip("100.64.1.1"));
    assert!(spec.packet(&outbound, true).is_ok());
    assert!(spec.packet(&inbound, false).is_ok());
    assert!(spec.packet(&outbound, false).is_err());
    assert!(spec.packet(&inbound, true).is_err());
    for other in ["192.168.40.0", "192.168.40.255", "192.168.41.1"] {
        assert!(
            spec.packet(&packet(ip("100.64.1.1"), ip(other)), true)
                .is_err()
        );
    }
    assert!(
        spec.packet(&packet(ip("100.64.1.2"), ip("192.168.40.7")), true)
            .is_err()
    );
    // Outside-prefix ICMP return sources are not promised by this original packet contract.
    assert!(
        spec.packet(&packet(ip("192.168.41.1"), ip("100.64.1.1")), false)
            .is_err()
    );
}
#[test]
fn packet_filter_rejects_checksum_fragments_options_ttl_protocol_and_length() {
    let spec = Spec::new(fields(Role::Router)).unwrap();
    let original = packet(ip("100.64.1.1"), ip("192.168.40.7"));
    for (at, value) in [(0, 0x46), (6, 0x20), (7, 1), (8, 0), (9, 50)] {
        let mut wrong = original.clone();
        wrong[at] = value;
        checksum(&mut wrong);
        assert!(spec.packet(&wrong, true).is_err());
    }
    let mut wrong = original.clone();
    wrong[10] ^= 1;
    assert!(spec.packet(&wrong, true).is_err());
    let mut wrong = original.clone();
    wrong.push(0);
    assert!(spec.packet(&wrong, true).is_err());
    assert!(spec.packet(&vec![0; 1281], true).is_err());
    let mut df = original;
    df[6] = 0x40;
    checksum(&mut df);
    assert!(spec.packet(&df, true).is_ok());
}
#[test]
fn consumer_plan_has_exact_prefix_and_all_gated_activation_requirements() {
    let p = Plan::build(
        &Spec::new(fields(Role::Consumer)).unwrap(),
        tun(),
        &observed(false),
        1,
    )
    .unwrap();
    assert_eq!(p.prepare().len(), 2);
    assert!(matches!(
        &p.prepare()[0],
        PrepareOperation::AddressNoPrefixRoute { prefix: 32, .. }
    ));
    let PrepareOperation::AddExclusiveRoute(r) = &p.prepare()[1] else {
        panic!("exact route");
    };
    assert_eq!(r.destination, prefix("192.168.40.0", 24));
    assert_eq!(r.preferred_source, ip("100.64.1.1"));
    assert_eq!(r.link, tun());
    for guard in [
        ActivationRequirement::OriginalTaskAndCleanupRetained,
        ActivationRequirement::FreshProviderAuthority,
        ActivationRequirement::ExactOriginalDownTun,
        ActivationRequirement::ExactAddressAndRouteReadback,
        ActivationRequirement::CurrentUnderlayAndPolicy,
    ] {
        assert!(p.before_tun_up().contains(&guard));
    }
    assert!(
        p.cleanup()
            .contains(&CleanupObligation::RemoveOnlyOriginalRoute(r.clone()))
    );
}
#[test]
fn consumer_rejects_prefix_overlay_underlay_policy_and_owned_link_conflicts() {
    let spec = Spec::new(fields(Role::Consumer)).unwrap();
    let mut cases = vec![];
    let mut o = observed(false);
    o.ordinary_policy_rules = false;
    cases.push(o);
    for address in ["100.64.1.1", "192.168.40.7"] {
        let mut o = observed(false);
        o.addresses.push(AddressObservation {
            address: ip(address),
            link: link(2, "eth0"),
        });
        cases.push(o);
        let mut o = observed(false);
        o.underlays.push(ip(address));
        cases.push(o);
        let mut o = observed(false);
        o.routes
            .push(route(prefix(address, 32), RouteKind::Unicast, 254));
        cases.push(o);
    }
    let mut o = observed(false);
    o.routes[0].link = tun();
    cases.push(o);
    for o in cases {
        assert!(Plan::build(&spec, tun(), &o, 1).is_err());
    }
}
#[test]
fn router_plan_has_return_route_and_tuple_scoped_firewall_and_cleanup() {
    let p = Plan::build(
        &Spec::new(fields(Role::Router)).unwrap(),
        tun(),
        &observed(true),
        1,
    )
    .unwrap();
    let PrepareOperation::AddExclusiveRoute(r) = &p.prepare()[1] else {
        panic!("return route");
    };
    assert_eq!(r.destination, prefix("100.64.1.1", 32));
    let PrepareOperation::InstallOwnedFirewall(fw) = &p.prepare()[2] else {
        panic!("firewall");
    };
    assert_eq!(fw.scope.egress.source, ip("192.168.40.1"));
    assert!(fw.outbound_tuple(30, 2, ip("100.64.1.1"), ip("192.168.40.7")));
    assert!(!fw.outbound_tuple(30, 2, ip("100.64.1.1"), ip("192.168.40.1")));
    assert!(!fw.outbound_tuple(30, 3, ip("100.64.1.1"), ip("192.168.40.7")));
    assert!(!fw.outbound_tuple(30, 2, ip("100.64.1.1"), ip("203.0.113.7")));
    assert!(fw.return_tuple(&fw.scope, 2, 30, ip("192.168.40.7"), ip("100.64.1.1"), true));
    let mut foreign = fw.scope.clone();
    foreign.allocation = [99; 16];
    assert!(!fw.return_tuple(&foreign, 2, 30, ip("192.168.40.7"), ip("100.64.1.1"), true));
    assert!(!fw.return_tuple(
        &fw.scope,
        2,
        30,
        ip("192.168.40.7"),
        ip("100.64.1.1"),
        false
    ));
    assert!(
        p.before_tun_up()
            .contains(&ActivationRequirement::OwnedScopedFirewall)
    );
    assert!(
        p.cleanup()
            .contains(&CleanupObligation::RemoveOwnedFirewallAfterTunAndRoute(
                fw.scope.clone()
            ))
    );
}
#[test]
fn router_requires_whole_prefix_direct_coverage_and_exact_egress_source() {
    let spec = Spec::new(fields(Role::Router)).unwrap();
    let mut cases = vec![];
    let mut o = observed(true);
    o.ipv4_forwarding = false;
    cases.push(o);
    let mut o = observed(true);
    o.routes.remove(1);
    cases.push(o);
    let mut o = observed(true);
    o.routes[1].gateway = Some(ip("192.168.40.2"));
    cases.push(o);
    let mut o = observed(true);
    o.routes[1].prefix = prefix("192.168.40.0", 25);
    cases.push(o);
    let mut o = observed(true);
    o.egress.as_mut().unwrap().source = ip("192.168.40.99");
    cases.push(o);
    let mut o = observed(true);
    o.egress.as_mut().unwrap().link.index = 99;
    cases.push(o);
    let mut o = observed(true);
    o.routes
        .push(route(prefix("192.168.40.64", 26), RouteKind::Unicast, 254));
    cases.push(o);
    for o in cases {
        assert!(Plan::build(&spec, tun(), &o, 1).is_err());
    }
}
#[test]
fn router_overlay_return_conflicts_and_expiry_never_produce_a_plan() {
    let spec = Spec::new(fields(Role::Router)).unwrap();
    for address in ["100.64.1.1", "100.64.1.2"] {
        let mut o = observed(true);
        o.routes
            .push(route(prefix(address, 32), RouteKind::Unicast, 254));
        assert!(Plan::build(&spec, tun(), &o, 1).is_err());
        let mut o = observed(true);
        o.addresses.push(AddressObservation {
            address: ip(address),
            link: link(2, "eth0"),
        });
        assert!(Plan::build(&spec, tun(), &o, 1).is_err());
    }
    assert!(Plan::build(&spec, tun(), &observed(true), 10_000).is_err());
}

#[test]
fn bound_underlay_endpoints_cannot_be_omitted_repeated_or_overlap_the_grant() {
    let valid = fields(Role::Consumer);
    let encoded = Spec::new(valid.clone()).unwrap().encode().unwrap();
    let mut missing = serde_json::from_slice::<serde_json::Value>(&encoded).unwrap();
    missing.as_object_mut().unwrap().remove("underlays");
    assert!(Spec::decode(&serde_json::to_vec(&missing).unwrap()).is_err());
    for bad in [
        vec![],
        vec!["0.0.0.0"],
        vec!["224.0.0.1"],
        vec!["192.168.40.7"],
        vec!["100.64.1.1"],
        vec!["192.0.2.1", "192.0.2.1"],
    ] {
        let mut value = valid.clone();
        value.underlays = bad.into_iter().map(|ip| ip.parse().unwrap()).collect();
        assert!(Spec::new(value).is_err());
    }
    let mut ipv6 = valid;
    ipv6.underlays = vec!["2001:db8::1".parse().unwrap()];
    assert!(Spec::new(ipv6).is_ok());
}

#[test]
fn local_tun_directions_invert_at_router_without_weakening_packet_checks() {
    let outbound = packet(ip("100.64.1.1"), ip("192.168.40.7"));
    let inbound = packet(ip("192.168.40.7"), ip("100.64.1.1"));
    for (role, operation, direction, valid, wrong) in [
        (
            Role::Consumer,
            TunDirection::ReadFromTun,
            PacketDirection::ConsumerToRouter,
            &outbound,
            &inbound,
        ),
        (
            Role::Consumer,
            TunDirection::WriteToTun,
            PacketDirection::RouterToConsumer,
            &inbound,
            &outbound,
        ),
        (
            Role::Router,
            TunDirection::ReadFromTun,
            PacketDirection::RouterToConsumer,
            &inbound,
            &outbound,
        ),
        (
            Role::Router,
            TunDirection::WriteToTun,
            PacketDirection::ConsumerToRouter,
            &outbound,
            &inbound,
        ),
    ] {
        let spec = Spec::new(fields(role)).unwrap();
        assert_eq!(role.packet_direction(operation), direction);
        assert!(spec.packet_for_tun(valid, operation).is_ok());
        assert!(spec.packet_for_tun(wrong, operation).is_err());
        let mut bad_checksum = valid.to_vec();
        bad_checksum[10] ^= 1;
        assert!(spec.packet_for_tun(&bad_checksum, operation).is_err());
        assert_eq!(
            spec.packet_in_direction(valid, direction),
            spec.packet(valid, direction == PacketDirection::ConsumerToRouter)
        );
    }
}
fn router_firewall() -> RouterFirewall {
    let p = Plan::build(
        &Spec::new(fields(Role::Router)).unwrap(),
        tun(),
        &observed(true),
        1,
    )
    .unwrap();
    let PrepareOperation::InstallOwnedFirewall(fw) = &p.prepare()[2] else {
        panic!("firewall");
    };
    fw.clone()
}
#[test]
fn exact_source_nat_excludes_local_edges_foreign_prefix_and_wrong_interfaces() {
    let fw = router_firewall();
    let client = ip("100.64.1.1");
    assert_eq!(
        fw.translated_source(30, 2, client, ip("192.168.40.7")),
        Some(ip("192.168.40.1"))
    );
    for denied in [
        "192.168.40.0",
        "192.168.40.255",
        "192.168.40.1",
        "192.168.41.7",
        "203.0.113.7",
    ] {
        assert_eq!(fw.translated_source(30, 2, client, ip(denied)), None);
        assert!(!fw.return_tuple(&fw.scope, 2, 30, ip(denied), client, true));
    }
    for (input, output, source) in [(31, 2, client), (30, 3, client), (30, 2, ip("100.64.1.2"))] {
        assert_eq!(
            fw.translated_source(input, output, source, ip("192.168.40.7")),
            None
        );
    }
    // /31 has two hosts rather than network/broadcast endpoints; the local-address deny still applies.
    let mut narrow = fw;
    narrow.scope.prefix = prefix("192.168.40.6", 31);
    assert!(narrow.outbound_tuple(30, 2, client, ip("192.168.40.6")));
    assert!(narrow.outbound_tuple(30, 2, client, ip("192.168.40.7")));
}
#[test]
fn return_state_comparison_requires_every_original_flow_identity_field() {
    let fw = router_firewall();
    let mut other = Vec::new();
    let mut s = fw.scope.clone();
    s.allocation = [9; 16];
    other.push(s);
    let mut s = fw.scope.clone();
    s.tun.index += 1;
    other.push(s);
    let mut s = fw.scope.clone();
    s.tun.name.push('x');
    other.push(s);
    let mut s = fw.scope.clone();
    s.egress.link.index += 1;
    other.push(s);
    let mut s = fw.scope.clone();
    s.egress.link.name.push('x');
    other.push(s);
    let mut s = fw.scope.clone();
    s.egress.source = ip("192.168.40.2");
    other.push(s);
    let mut s = fw.scope.clone();
    s.consumer = ip("100.64.1.3");
    other.push(s);
    let mut s = fw.scope.clone();
    s.prefix = prefix("192.168.40.0", 25);
    other.push(s);
    for scope in other {
        assert!(!fw.return_tuple(&scope, 2, 30, ip("192.168.40.7"), ip("100.64.1.1"), true));
    }
    assert!(!fw.return_tuple(&fw.scope, 3, 30, ip("192.168.40.7"), ip("100.64.1.1"), true));
    assert!(!fw.return_tuple(&fw.scope, 2, 31, ip("192.168.40.7"), ip("100.64.1.1"), true));
    assert!(!fw.return_tuple(&fw.scope, 2, 30, ip("192.168.40.7"), ip("100.64.1.3"), true));
    assert!(!fw.return_tuple(
        &fw.scope,
        2,
        30,
        ip("192.168.40.7"),
        ip("100.64.1.1"),
        false
    ));
}
#[test]
fn router_keeps_deny_boundary_until_original_tun_and_route_are_absent() {
    let fw = router_firewall();
    let planned = fw.rule_plan();
    assert!(matches!(planned.rules(), [
        RouterRuleRequirement::DropHostInput { tun: input },
        RouterRuleRequirement::ForwardConsumer { scope: outbound, denied_destinations },
        RouterRuleRequirement::ForwardReturn { scope: inbound, denied_sources },
        RouterRuleRequirement::DropOtherTunForwarding { tun: forwarded },
        RouterRuleRequirement::ExactSourceNat { scope: nat, translated_source },
    ] if input == &fw.scope.tun && forwarded == input && outbound == &fw.scope && inbound == outbound
        && nat == outbound && denied_destinations == &fw.denied_local_addresses
        && denied_sources == denied_destinations && translated_source == &fw.scope.egress.source));
    assert!(matches!(planned.cleanup(), [
        RouterFirewallCleanup::CloseAdmissionAndKeepDenyBoundary(a),
        RouterFirewallCleanup::JoinOriginalPacketWorkers(b),
        RouterFirewallCleanup::DisableOriginalTun(tun),
        RouterFirewallCleanup::RemoveOriginalRouteAndCloseTun(c),
        RouterFirewallCleanup::ObserveOriginalTunAndRouteAbsent(d),
        RouterFirewallCleanup::RetireRecordedOwnedFlows(e),
        RouterFirewallCleanup::RemoveOriginalFirewall(f),
    ] if a == &fw.scope && b == a && c == a && d == a && e == a && f == a && tun == &fw.scope.tun));
}
