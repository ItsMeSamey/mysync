use super::*;
use crate::mesh_helper::spec::SpecFields;

fn peer() -> MeshLeaseSpec {
    MeshLeaseSpec::new(SpecFields {
        version: 1,
        host_lease: [1; 16],
        grant_sequence: 1,
        lease: [2; 16],
        account: [3; 32],
        local_device: [4; 32],
        peer_device: [5; 32],
        provider_instance: [6; 16],
        session: "owned-mesh-session".into(),
        generation: 7,
        policy_revision: 8,
        agreement_digest: [9; 32],
        local: "100.64.1.2".parse().unwrap(),
        peer: "100.64.1.3".parse().unwrap(),
        mtu: 1280,
    })
    .unwrap()
}
fn link() -> OwnedLinkName {
    OwnedLinkName {
        index: 12,
        name: "tun12".into(),
    }
}
fn row() -> Value {
    json!({"dst":"100.64.1.3", "table":254, "dev":"tun12", "prefsrc":"100.64.1.2",
        "scope":"link", "protocol":192, "flags":["linkdown"]})
}
#[test]
fn exact_peer_cleanup_refuses_changed_route_ownership_and_extra_selectors() {
    let spec = peer();
    assert!(exact_peer(&row(), &spec, &link()));
    for (field, value) in [
        ("dev", json!("another-tun")),
        ("protocol", json!(4)),
        ("table", json!(100)),
        ("prefsrc", json!("100.64.1.4")),
        ("dst", json!("100.64.1.0/24")),
        ("scope", json!("global")),
        ("type", json!("blackhole")),
        ("flags", json!(["dead"])),
        ("metric", json!(12)),
        ("gateway", json!("192.0.2.1")),
    ] {
        let mut changed = row();
        changed[field] = value;
        assert!(
            !exact_peer(&changed, &spec, &link()),
            "must refuse changed {field}"
        );
    }
    let mut equal = row();
    equal["dst"] = json!("100.64.1.3/32");
    equal["scope"] = json!(253);
    equal["flags"] = json!([]);
    assert!(exact_peer(&equal, &spec, &link()));
}
#[test]
fn first_address_and_later_peer_routes_reject_known_underlay_overlap() {
    let spec = peer();
    let local = spec.fields().local;
    let remote = spec.fields().peer;
    // A destination carried by an ordinary default route still becomes captured by
    // assigning the exact local /32. This check precedes TUN/address creation.
    assert!(validate_underlays(&[IpAddr::V4(local)], [local].into_iter()).is_err());
    assert!(validate_underlays(&[IpAddr::V4(remote)], [local, remote].into_iter()).is_err());
    assert!(validate_underlays(&[], [local].into_iter()).is_err());
    assert!(validate_underlays(&["0.0.0.0".parse().unwrap()], [local].into_iter()).is_err());
    let ordinary = [
        "192.0.2.19".parse().unwrap(),
        "2001:db8::19".parse().unwrap(),
    ];
    assert!(validate_underlays(&ordinary, [local, remote].into_iter()).is_ok());
    // Another peer's retained /32 is included, not just the peer being added.
    assert!(
        validate_underlays(
            &["100.64.1.4".parse().unwrap()],
            [local, remote, "100.64.1.4".parse().unwrap()].into_iter()
        )
        .is_err()
    );
}
#[test]
fn peer_add_and_delete_are_exact_and_never_replace_or_default() {
    let add = peer_arguments("add", &peer(), &link());
    let delete = peer_arguments("del", &peer(), &link());
    assert_eq!(add[3], "100.64.1.3/32");
    assert_eq!(&add[3..], &delete[3..]);
    assert_eq!(add[2], "add");
    assert_eq!(delete[2], "del");
    assert!(!add.iter().any(|arg| matches!(
        arg.as_str(),
        "replace" | "default" | "rule" | "mark" | "via"
    )));
}
