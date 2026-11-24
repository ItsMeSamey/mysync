//! Pure route/ownership decisions and retained async wait; no root helper or network operation.
use super::*;
use crate::subnet_helper::spec::{FAMILY, Fields, MTU};

fn spec() -> Spec {
    Spec::new(Fields {
        family: FAMILY.into(),
        allocation: [1; 16],
        role: Role::Consumer,
        account: [2; 32],
        local_device: [3; 32],
        remote_device: [4; 32],
        provider_instance: [5; 16],
        session: "owned-consumer-session".into(),
        generation: 6,
        local_address: "100.64.1.2".parse().unwrap(),
        consumer_address: "100.64.1.2".parse().unwrap(),
        prefix: Ipv4Prefix::new("192.168.40.0".parse().unwrap(), 24).unwrap(),
        mtu: MTU,
        grant_revision: 7,
        publication_revision: 8,
        expires_at_ms: u64::MAX,
        underlays: vec![
            "192.0.2.19".parse().unwrap(),
            "2001:db8::19".parse().unwrap(),
        ],
    })
    .unwrap()
}
fn link() -> OwnedLinkName {
    OwnedLinkName {
        index: 12,
        name: "tun12".into(),
    }
}
fn route() -> Value {
    json!({"dst":"192.168.40.0/24", "table":254, "dev":"tun12", "prefsrc":"100.64.1.2",
        "scope":"link", "protocol":192, "flags":["linkdown"]})
}
fn local_route() -> Value {
    json!({"dst":"100.64.1.2", "table":255, "type":"local", "dev":"tun12",
        "prefsrc":"100.64.1.2", "scope":"host", "protocol":2, "flags":[]})
}
#[test]
fn consumer_add_and_remove_are_exact_exclusive_prefix_operations() {
    let add = route_arguments("add", &spec(), &link());
    let remove = route_arguments("del", &spec(), &link());
    assert_eq!(add[3], "192.168.40.0/24");
    assert_eq!(&add[3..], &remove[3..]);
    assert_eq!(add[2], "add");
    assert_eq!(remove[2], "del");
    assert!(!add.iter().any(|arg| matches!(
        arg.as_str(),
        "replace" | "default" | "rule" | "mark" | "via" | "flush"
    )));
}
#[test]
fn consumer_readback_rejects_changed_route_owner_and_extra_selectors() {
    assert!(exact_route(&route(), &spec(), &link()));
    for (field, value) in [
        ("dev", json!("tun99")),
        ("protocol", json!(4)),
        ("table", json!(100)),
        ("prefsrc", json!("100.64.1.3")),
        ("dst", json!("192.168.40.0/25")),
        ("scope", json!("global")),
        ("type", json!("blackhole")),
        ("metric", json!(1)),
        ("gateway", json!("192.0.2.1")),
        ("flags", json!(["dead"])),
    ] {
        let mut changed = route();
        changed[field] = value;
        assert!(!exact_route(&changed, &spec(), &link()), "changed {field}");
    }
    let mut numeric = route();
    numeric["scope"] = json!(253);
    numeric["flags"] = json!([]);
    assert!(exact_route(&numeric, &spec(), &link()));
}
#[test]
fn unknown_or_failed_add_never_adopts_observed_matching_route_for_deletion() {
    for state in [
        RouteOwnership::NotAttempted,
        RouteOwnership::Unknown,
        RouteOwnership::Removed,
    ] {
        assert!(delete_owned(state, &[route()], &spec(), &link()).is_err());
        assert!(!delete_owned(state, &[], &spec(), &link()).unwrap());
    }
    assert!(delete_owned(RouteOwnership::Owned, &[route()], &spec(), &link()).unwrap());
    assert!(!delete_owned(RouteOwnership::Owned, &[], &spec(), &link()).unwrap());
    assert!(delete_owned(RouteOwnership::Owned, &[route(), route()], &spec(), &link()).is_err());
    let mut changed = route();
    changed["dev"] = json!("other");
    assert!(delete_owned(RouteOwnership::Owned, &[changed], &spec(), &link()).is_err());
}
#[test]
fn consumer_conflicts_refuse_foreign_prefix_overlay_and_own_extra_routes() {
    let spec = spec();
    let ordinary = json!({"dst":"default", "dev":"eth0"});
    assert!(conflicts(&spec, None, false, std::slice::from_ref(&ordinary), &[]).is_ok());
    for destination in [
        "192.168.0.0/16",
        "192.168.40.128/25",
        "100.64.1.0/24",
        "100.64.1.2",
    ] {
        assert!(
            conflicts(
                &spec,
                None,
                false,
                &[json!({"dst":destination,"dev":"eth0"})],
                &[]
            )
            .is_err()
        );
    }
    for address in ["192.168.40.23", "100.64.1.2"] {
        assert!(
            conflicts(
                &spec,
                None,
                false,
                &[],
                &[json!({"ifindex":9,"ifname":"eth0",
            "addr_info":[{"local":address}]})]
            )
            .is_err()
        );
    }
    assert!(
        conflicts(
            &spec,
            Some(&link()),
            true,
            &[ordinary, local_route(), route()],
            &[]
        )
        .is_ok()
    );
    assert!(conflicts(&spec, Some(&link()), false, &[route()], &[]).is_err());
    let mut extra = local_route();
    extra["metric"] = json!(5);
    assert!(conflicts(&spec, Some(&link()), false, &[extra], &[]).is_err());
    assert!(
        conflicts(
            &spec,
            Some(&link()),
            true,
            &[json!({"dst":"default","dev":"tun12"})],
            &[]
        )
        .is_err()
    );
    assert!(conflicts(&spec, None, false, &[json!({"dst":"nonsense"})], &[]).is_err());
}
#[test]
fn both_roles_require_exact_current_bound_underlays() {
    let spec = spec();
    assert!(valid_underlays(&spec, &spec.fields().underlays).is_ok());
    for values in [
        vec![],
        vec!["192.0.2.20".parse().unwrap()],
        vec!["192.168.40.1".parse().unwrap()],
        vec!["100.64.1.2".parse().unwrap()],
        vec!["0.0.0.0".parse().unwrap()],
        vec!["224.0.0.1".parse().unwrap()],
    ] {
        assert!(valid_underlays(&spec, &values).is_err());
    }
    let mut reordered = spec.fields().underlays.clone();
    reordered.reverse();
    assert!(valid_underlays(&spec, &reordered).is_err());
    let mut expired = spec.fields().clone();
    expired.expires_at_ms = 1;
    assert!(check_current(&Spec::new(expired).unwrap(), &spec.fields().underlays).is_err());
    let mut fields = spec.fields().clone();
    fields.role = Role::Router;
    fields.local_address = "100.64.1.3".parse().unwrap();
    assert!(check_current(&Spec::new(fields).unwrap(), &spec.fields().underlays).is_ok());
}
#[test]
fn pre_io_cancel_needs_no_phantom_task_but_exposed_cleanup_requires_join_and_release() {
    assert!(cleanup_ready(false, false, 1).is_ok());
    assert!(cleanup_ready(true, false, 1).is_err());
    assert!(cleanup_ready(true, true, 2).is_err());
    assert!(cleanup_ready(true, true, 1).is_ok());
    assert!(cleanup_ready(false, false, 2).is_err());
}
pub(super) fn inert_state() -> State {
    // This test never calls journal/command/TUN operations. The read-only parent is retained.
    let directory = std::env::temp_dir();
    let (progress, _) = watch::channel("owned-test".into());
    State {
        spec: spec(),
        allocator: None,
        journal: RootJournal::new(directory.clone(), File::open(directory).unwrap()),
        progress,
        device: None,
        original: None,
        route: RouteOwnership::NotAttempted,
        router: None,
        exposed: false,
        quiesced: false,
        prepared: false,
        enabled: false,
        closing: false,
        closed: false,
        sequence: 0,
        command_sequence: 0,
        command_inflight: false,
        initialized: Ok(()),
    }
}
#[tokio::test]
async fn cancelled_wait_retains_original_operation_then_returns_same_joined_result() {
    let (release, blocked) = tokio::sync::oneshot::channel::<()>();
    let operation = tokio::spawn(async move {
        let _ = blocked.await;
        Ok(Receipt::Closed)
    });
    let mut owner = ConsumerRouteLease {
        state: Arc::new(Mutex::new(inert_state())),
        operation: Some(operation),
        result: None,
        join_failed: false,
    };
    let timed_out = tokio::time::timeout(Duration::from_millis(10), owner.wait())
        .await
        .is_err();
    let retained = owner.operation.is_some();
    let rejects_replacement = owner.start(Operation::Close).is_err();
    // Release and join before assertions, including the failed-timeout assertion path.
    let _ = release.send(());
    let joined = owner.wait().await;
    let repeated = owner.wait().await;
    assert!(timed_out && retained && rejects_replacement);
    assert!(matches!(joined, Ok(Receipt::Closed)));
    assert!(matches!(repeated, Ok(Receipt::Closed)));
    assert!(owner.operation.is_none());
}
#[tokio::test]
async fn original_closed_state_is_idempotent_and_unknown_command_blocks_reentry() {
    let mut state = inert_state();
    state.closed = true;
    assert!(matches!(
        state.execute(Operation::Close).await,
        Ok(Receipt::Closed)
    ));
    assert!(matches!(
        state.execute(Operation::Close).await,
        Ok(Receipt::Closed)
    ));
    assert!(
        state
            .execute(Operation::Prepare {
                underlays: spec().fields().underlays.clone()
            })
            .await
            .is_err()
    );
    state.closed = false;
    state.command_inflight = true;
    assert!(state.execute(Operation::Close).await.is_err());
    assert_eq!(state.sequence, 0);
}

#[tokio::test]
async fn router_inspection_rejects_expired_or_missing_original_scope_before_capacity() {
    for expired in [true, false] {
        let mut state = inert_state();
        let mut fields = state.spec.fields().clone();
        fields.role = Role::Router;
        fields.local_address = "100.64.1.3".parse().unwrap();
        if expired {
            fields.expires_at_ms = 1;
        }
        state.spec = Spec::new(fields).unwrap();
        state.prepared = true;
        state.enabled = true;
        // These two failures precede any kernel read or command. Before the
        // scope check, both were hidden by a nonterminal capacity notice.
        let error = state.execute(Operation::InspectRouter).await.unwrap_err();
        assert_eq!(
            error,
            if expired {
                "Original subnet agreement expired"
            } else {
                "Original consumer TUN missing"
            }
        );
        assert_eq!(state.sequence, 0);
        assert_eq!(state.command_sequence, 0);
        assert!(!state.command_inflight && !state.closed);
        assert!(state.device.is_none() && state.allocator.is_none());
    }
}
