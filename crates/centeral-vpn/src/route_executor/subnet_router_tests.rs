//! Real executor decoding and ownership decisions, without OS operations or authority.
use super::*;
use crate::subnet_helper::spec::{FAMILY, Fields, MTU};

fn spec() -> Spec {
    Spec::new(Fields {
        family: FAMILY.into(),
        allocation: [7; 16],
        role: Role::Router,
        account: [2; 32],
        local_device: [3; 32],
        remote_device: [4; 32],
        provider_instance: [5; 16],
        session: "owned-router".into(),
        generation: 6,
        local_address: "100.64.1.3".parse().unwrap(),
        consumer_address: "100.64.1.2".parse().unwrap(),
        prefix: Ipv4Prefix::new("192.168.40.0".parse().unwrap(), 24).unwrap(),
        mtu: MTU,
        grant_revision: 7,
        publication_revision: 8,
        expires_at_ms: u64::MAX,
        underlays: vec!["192.0.2.19".parse().unwrap()],
    })
    .unwrap()
}
fn tun() -> OwnedLinkName {
    OwnedLinkName {
        index: 12,
        name: "tun12".into(),
    }
}
fn addresses() -> Vec<Value> {
    vec![
        json!({"ifindex":1,"ifname":"lo","addr_info":[{"local":"127.0.0.1"}]}),
        json!({"ifindex":2,"ifname":"eth0","addr_info":[{"local":"192.168.40.1"}]}),
        json!({"ifindex":3,"ifname":"eth1","addr_info":[{"local":"192.0.2.10"}]}),
    ]
}
fn routes() -> Vec<Value> {
    vec![
        json!({"dst":"default","dev":"eth1","gateway":"192.0.2.1"}),
        json!({"dst":"192.168.40.0/24","dev":"eth0","scope":"link","protocol":2,"prefsrc":"192.168.40.1"}),
        json!({"dst":"192.168.40.1","dev":"eth0","scope":"host","protocol":2,"type":"local","table":255}),
        json!({"dst":"192.168.40.255","dev":"eth0","scope":"link","protocol":2,"type":"broadcast","table":255}),
    ]
}
pub(super) fn owner() -> FirewallOwner {
    FirewallOwner::new(observe_rows(&spec(), &tun(), false, &routes(), &addresses(), true).unwrap())
}
fn snapshot(owner: &FirewallOwner) -> Value {
    json!({"nftables":[{"table":{"family":"inet","name":owner.table,"comment":owner.generation,"handle":42}},
        {"chain":{"family":"inet","table":owner.table,"name":"transit","handle":43}},
        {"set":{"family":"inet","table":owner.table,"name":"flows","handle":44,"size":1024,"flags":["dynamic"]}}]})
}
#[test]
fn router_observation_requires_direct_unique_egress_and_existing_forwarding() {
    let original = owner();
    assert_eq!(original.firewall.scope.egress.link.index, 2);
    assert_eq!(
        original.firewall.scope.egress.source.to_string(),
        "192.168.40.1"
    );
    assert_eq!(route_arguments("add", &spec(), &tun())[3], "100.64.1.2/32");
    assert!(observe_rows(&spec(), &tun(), false, &routes(), &addresses(), false).is_err());
    for field in ["gateway", "nexthops", "encap"] {
        let mut changed = routes();
        changed[1][field] = json!("192.168.40.2");
        assert!(observe_rows(&spec(), &tun(), false, &changed, &addresses(), true).is_err());
    }
    let mut duplicate = routes();
    duplicate.push(duplicate[1].clone());
    assert!(observe_rows(&spec(), &tun(), false, &duplicate, &addresses(), true).is_err());
    let mut foreign_source = routes();
    foreign_source[1]["prefsrc"] = json!("192.168.40.99");
    assert!(observe_rows(&spec(), &tun(), false, &foreign_source, &addresses(), true).is_err());
    let mut unrelated = routes();
    unrelated.push(json!({"dst":"172.18.0.0/16","dev":"docker0","flags":["linkdown"]}));
    unrelated.push(json!({"dst":"203.0.113.0/24","type":"blackhole"}));
    assert_eq!(
        observe_rows(&spec(), &tun(), false, &unrelated, &addresses(), true).unwrap(),
        original.firewall
    );
    for unresolved in [
        json!({"dst":"203.0.113.0/24","nexthops":[{"dev":"tun12","weight":1}]}),
        json!({"dst":"203.0.113.0/24","nhid":42}),
    ] {
        let mut rows = routes();
        rows.push(unresolved);
        assert!(observe_rows(&spec(), &tun(), false, &rows, &addresses(), true).is_err());
    }
    for destination in [
        "192.168.40.0/25",
        "100.64.1.2/32",
        "100.64.1.3/32",
        "192.0.2.19/32",
        "default",
    ] {
        for conflict in [
            json!({"dst":destination,"type":"blackhole"}),
            json!({"dst":destination,"dev":"eth0","flags":["linkdown"]}),
        ] {
            let mut relevant = routes();
            relevant.push(conflict);
            assert!(observe_rows(&spec(), &tun(), false, &relevant, &addresses(), true).is_err());
        }
    }
}
#[test]
fn exact_owned_rows_are_excluded_but_extra_router_routes_and_changed_egress_are_not() {
    let before = owner().firewall;
    let mut addresses = addresses();
    addresses.push(json!({"ifindex":12,"ifname":"tun12","addr_info":[{"local":"100.64.1.3"}]}));
    let mut rows = routes();
    rows.push(json!({"dst":"100.64.1.3","dev":"tun12","table":255,"type":"local","scope":"host","protocol":2,"prefsrc":"100.64.1.3"}));
    rows.push(json!({"dst":"100.64.1.2/32","dev":"tun12","table":254,"scope":"link","protocol":192,"prefsrc":"100.64.1.3"}));
    assert_eq!(
        observe_rows(&spec(), &tun(), true, &rows, &addresses, true).unwrap(),
        before
    );
    assert!(observe_rows(&spec(), &tun(), false, &rows, &addresses, true).is_err());
    let mut changed = addresses.clone();
    changed[1]["ifindex"] = json!(99);
    assert_ne!(
        observe_rows(&spec(), &tun(), true, &rows, &changed, true).unwrap(),
        before
    );
    rows.push(json!({"dst":"192.168.41.0/24","dev":"tun12","scope":"link"}));
    assert!(observe_rows(&spec(), &tun(), true, &rows, &addresses, true).is_err());
}
#[test]
fn firewall_script_scopes_both_directions_and_never_authorizes_on_state_alone() {
    let owner = owner();
    let text = script(&owner);
    assert!(text.starts_with(&format!("create table inet {}", owner.table)));
    assert!(text.contains("ct status & (confirmed | dnat | 0xe000) == 0"));
    assert!(text.contains("iif 12 iifname \"tun12\" oif 2 oifname \"eth0\" ip saddr 100.64.1.2 ip daddr 192.168.40.0/24"));
    assert!(text.contains("iif 2 iifname \"eth0\" oif 12 oifname \"tun12\" ip saddr 192.168.40.0/24 ip daddr 100.64.1.2 ct direction reply"));
    assert!(text.contains("ct original ip saddr 100.64.1.2 ct original ip daddr 192.168.40.0/24"));
    assert!(text.contains("ip daddr 192.168.40.1 drop"));
    assert!(text.contains("ip daddr 192.168.40.0 drop"));
    assert!(text.contains("ip saddr 192.168.40.255 drop"));
    assert!(text.contains("snat ip to 192.168.40.1"));
    let learn = text.split("chain learn").nth(1).unwrap();
    assert!(learn.contains("ip saddr 192.168.40.1 ip daddr 192.168.40.0/24"));
    assert!(learn.contains("ct original ip saddr 100.64.1.2"));
    assert!(learn.contains("ct reply ip daddr 192.168.40.1"));
    assert!(learn.contains("ct status & confirmed == 0 ct state new add @flows"));
    assert!(learn.contains(&format!(
        "{KEY} @flows accept; iif 12 iifname \"tun12\" drop"
    )));
    let fallback = format!("ct direction reply {KEY} @flows drop;");
    assert_eq!(text.matches(&fallback).count(), 3); // Input/output/forward; no removed-oif dependency.
    for forbidden in [
        "masquerade",
        "flush",
        "ct mark",
        "ct zone",
        "sysctl",
        "policy drop",
    ] {
        assert!(!text.contains(forbidden), "{forbidden}");
    }
}
#[test]
fn matching_table_data_does_not_mint_ownership_and_changed_generation_or_rules_cannot_be_deleted() {
    let mut owner = owner();
    let original = snapshot(&owner);
    owner.snapshot = Some(configuration(&original, &owner.table).unwrap());
    for state in [
        Ownership::NotAttempted,
        Ownership::Unknown,
        Ownership::Removed,
    ] {
        owner.ownership = state;
        assert!(owner.match_snapshot(&original).is_err());
    }
    owner.ownership = Ownership::Owned;
    assert_eq!(owner.match_snapshot(&original).unwrap(), 42);
    for (field, value) in [
        ("handle", json!(99)),
        ("comment", json!("foreign")),
        ("family", json!("ip")),
        ("name", json!("other")),
    ] {
        let mut changed = original.clone();
        changed["nftables"][0]["table"][field] = value;
        assert!(owner.match_snapshot(&changed).is_err());
    }
    let mut changed = original.clone();
    changed["nftables"][1]["chain"]["name"] = json!("replacement");
    assert!(owner.match_snapshot(&changed).is_err());
    assert!(table_handle(&json!({"nftables":[]}), &owner.table, &owner.generation).is_err());
}

fn captured_key() -> Value {
    json!({"concat":["100.64.1.2","192.168.40.8",6,43210,443,"192.168.40.8","192.168.40.1",6,443,52123,2712847316u32]})
}
#[test]
fn captured_flow_inventory_is_scoped_and_does_not_change_firewall_configuration() {
    let mut owner = owner();
    let mut current = snapshot(&owner);
    owner.ownership = Ownership::Owned;
    owner.snapshot = Some(configuration(&current, &owner.table).unwrap());
    assert!(captured(&current, &owner).unwrap().is_empty());
    current["nftables"][2]["set"]["elem"] = json!([captured_key()]);
    current["nftables"][2]["set"]["count"] = json!(1);
    let flows = captured(&current, &owner).unwrap();
    assert_eq!(flows.len(), 1);
    assert_eq!(flows[0].id, [0xa1, 0xb2, 0xc3, 0xd4]);
    // Simulate a kernel nf_ct_get_id() of0x12345678 on both byte orders.
    // nft's big-endian ID datatype produces different JSON numbers, but
    // capture must restore precisely the same opaque bytes as CTA_ID.
    for (json_id, opaque) in [
        (0x78563412u32, [0x78, 0x56, 0x34, 0x12]),
        (0x12345678u32, [0x12, 0x34, 0x56, 0x78]),
    ] {
        let mut changed = current.clone();
        changed["nftables"][2]["set"]["elem"][0]["concat"][10] = json!(json_id);
        assert_eq!(captured(&changed, &owner).unwrap()[0].id, opaque);
    }
    assert_eq!(flows[0].original.source, spec().fields().consumer_address);
    assert_eq!(
        flows[0].reply.transport,
        OriginalTransport::Tcp {
            source: 443,
            destination: 52123
        }
    );
    for (index, value) in [
        (0, json!("100.64.1.9")),
        (1, json!("192.168.41.8")),
        (1, json!("192.168.40.1")),
        (5, json!("192.168.40.9")),
        (6, json!("192.168.40.9")),
        (7, json!(17)),
        (10, json!(4294967296u64)),
    ] {
        let mut changed = current.clone();
        changed["nftables"][2]["set"]["elem"][0]["concat"][index] = value;
        assert!(captured(&changed, &owner).is_err());
    }
    current["nftables"][2]["set"]["elem"] = json!([captured_key(), captured_key()]);
    assert!(captured(&current, &owner).is_err());
    current["nftables"][2]["set"]["elem"] = json!(vec![captured_key(); MAX_FLOWS + 1]);
    assert!(captured(&current, &owner).is_err());
}

#[test]
fn lost_flow_witness_cannot_release_an_owned_or_unknown_allocation() {
    assert!(absence_closes_owner(Ownership::NotAttempted, false));
    assert!(absence_closes_owner(Ownership::Removed, false));
    assert!(!absence_closes_owner(Ownership::Unknown, false));
    assert!(!absence_closes_owner(Ownership::Unknown, true));
    assert!(!absence_closes_owner(Ownership::Owned, false));
    assert!(absence_closes_owner(Ownership::Owned, true));
}
#[test]
fn router_future_remains_owned_and_send_without_constructing_resources() {
    fn require_send<T: Send>(_: T) {}
    fn witness(state: Arc<Mutex<State>>) {
        require_send(async move {
            state
                .lock()
                .await
                .execute(Operation::Prepare { underlays: vec![] })
                .await
        });
    }
    let _ = witness as fn(Arc<Mutex<State>>);
}

// Synthetic inventory for ownership/parser contracts only. Placeholder expressions
// and simplified chain fields do not qualify actual nft output compatibility.
fn create_echo(owner: &FirewallOwner) -> (ChildReceipt, Value) {
    let mut rows = vec![json!({"table":{"family":"inet","name":owner.table,
        "comment":owner.generation,"handle":42}})];
    for (index, name) in ["host", "local", "transit", "translate", "learn"]
        .iter()
        .enumerate()
    {
        rows.push(
            json!({"chain":{"family":"inet","table":owner.table,"name":name,
            "handle":100+index,"type":"filter","policy":"accept"}}),
        );
    }
    rows.push(
        json!({"set":{"family":"inet","table":owner.table,"name":"flows",
        "handle":200,"size":1024,"flags":["dynamic"]}}),
    );
    let mut handle = 300;
    for (chain, count) in create_receipt::rule_counts(owner) {
        for index in 0..count {
            rows.push(
                json!({"rule":{"family":"inet","table":owner.table,"chain":chain,
                "handle":handle,"expr":[{"test-original-rule":index}]}}),
            );
            handle += 1;
        }
    }
    let current = json!({"nftables":rows});
    let echo: Vec<_> = rows
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            if index == 0 {
                json!({"create":row})
            } else {
                json!({"add":row})
            }
        })
        .collect();
    (
        ChildReceipt {
            started: true,
            exit_code: Some(0),
            timed_out: false,
            stdout: json!({"nftables":echo}).to_string(),
            stderr: String::new(),
            stdout_complete: true,
            stderr_complete: true,
            errors: vec![],
        },
        current,
    )
}

#[test]
fn original_create_echo_retains_cleanup_identity_without_any_later_observation() {
    let mut owner = owner();
    let (receipt, current) = create_echo(&owner);
    owner.ownership = Ownership::Unknown;
    create_receipt::retain(&mut owner, &receipt).unwrap();
    // No list/observation supplied identity: later exact cleanup compares to
    // the original receipt even when post-create journal/observation never ran.
    assert_eq!(owner.ownership, Ownership::Owned);
    assert_eq!(owner.match_snapshot(&current).unwrap(), 42);
    let original = owner.snapshot.clone();
    assert!(create_receipt::retain(&mut owner, &receipt).is_err());
    assert_eq!(owner.snapshot, original);
    let mut changed = current.clone();
    changed["nftables"][0]["table"]["handle"] = json!(99);
    assert!(owner.match_snapshot(&changed).is_err());
    changed = current.clone();
    changed["nftables"][7]["rule"]["expr"] = json!([{"accept":null}]);
    assert!(owner.match_snapshot(&changed).is_err());
}

#[test]
fn original_create_comparison_canonicalizes_objects_but_preserves_rule_order() {
    let mut owner = owner();
    let (receipt, mut current) = create_echo(&owner);
    owner.ownership = Ownership::Unknown;
    create_receipt::retain(&mut owner, &receipt).unwrap();
    let rows = current["nftables"].as_array_mut().unwrap();
    rows[..7].reverse();
    assert!(owner.match_snapshot(&current).is_ok());
    current["nftables"].as_array_mut().unwrap().swap(7, 8);
    assert!(owner.match_snapshot(&current).is_err());
}

#[test]
fn original_create_incomplete_duplicate_foreign_or_wrong_operation_never_gains_ownership() {
    for case in 0..12 {
        let mut owner = owner();
        let (mut receipt, _) = create_echo(&owner);
        let mut echo: Value = serde_json::from_str(&receipt.stdout).unwrap();
        let rows = echo["nftables"].as_array_mut().unwrap();
        match case {
            0 => {
                rows.pop();
            }
            1 => rows[8] = rows[7].clone(),
            2 => rows[0]["create"]["table"]["comment"] = json!("foreign"),
            3 => rows[1]["add"]["chain"]["family"] = json!("ip"),
            4 => rows[2]["add"]["chain"]["name"] = json!("host"),
            5 => rows[6]["add"]["set"]["table"] = json!("foreign"),
            6 => rows[7]["add"]["rule"]["handle"] = json!(0),
            7 => rows[7]["add"]["rule"]["expr"] = json!([]),
            8 => rows[7]["add"]["rule"]["chain"] = json!("foreign"),
            9 => {
                let body = rows[7]["add"].take();
                rows[7] = json!({"delete":body});
            }
            10 => rows[6]["add"]["set"]["elem"] = json!([]),
            _ => {
                rows[0]["unexpected"] = json!(true);
            }
        }
        receipt.stdout = echo.to_string();
        owner.ownership = Ownership::Unknown;
        assert!(
            create_receipt::retain(&mut owner, &receipt).is_err(),
            "case {case}"
        );
        assert_eq!(owner.ownership, Ownership::Unknown);
        assert!(owner.snapshot.is_none());
    }
}

#[test]
fn original_create_reply_loss_stays_unknown_but_unspawned_command_is_not_created() {
    for case in 0..7 {
        let mut owner = owner();
        let (mut receipt, current) = create_echo(&owner);
        match case {
            0 => receipt.stdout_complete = false,
            1 => receipt.stderr_complete = false,
            2 => receipt.stdout.clear(),
            3 => receipt.exit_code = Some(1),
            4 => receipt.timed_out = true,
            5 => receipt.errors.push("lost output task".into()),
            _ => {
                receipt.started = false;
                receipt.exit_code = None;
            }
        }
        owner.ownership = Ownership::Unknown;
        assert!(create_receipt::retain(&mut owner, &receipt).is_err());
        assert_eq!(
            owner.ownership,
            if case == 6 {
                Ownership::NotCreated
            } else {
                Ownership::Unknown
            }
        );
        assert!(owner.snapshot.is_none());
        assert!(owner.match_snapshot(&current).is_err());
        assert_eq!(absence_closes_owner(owner.ownership, false), case == 6);
        assert_ne!(
            owner.ownership,
            Ownership::NotAttempted,
            "creation cannot be replayed"
        );
    }
}
