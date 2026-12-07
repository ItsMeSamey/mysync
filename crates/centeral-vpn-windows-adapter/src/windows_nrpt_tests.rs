use super::*;
use centeral_sdk::protocol::SessionOperationId;

const GENERATED: &str = "{6a78d8d1-231d-4d1e-bc23-fb593e11a53d}";
const FOREIGN: &str = "{53aac24b-9610-4a9d-bd34-fc2c67091c1f}";

fn binding(sequence: u64) -> LeaseBinding {
    LeaseBinding {
        provider_instance_id: "provider".into(),
        provider_generation: 1,
        account_id: "account".into(),
        session_id: "session".into(),
        owner_app_id: "app".into(),
        peer_account_id: "peer-account".into(),
        peer_id: "peer".into(),
        operation_id: SessionOperationId {
            namespace: "a".repeat(32),
            sequence,
        },
        lease_id: "lease".into(),
        underlay_epoch: 1,
        config_digest: "c".repeat(64),
    }
}

fn flags() -> Flags {
    Flags {
        da: Some(false),
        da_security: None,
        dnssec: Some(false),
        dnssec_validation: Some(false),
        dnssec_security: None,
        da_servers: Vec::new(),
        da_proxy_type: String::new(),
        da_proxy: String::new(),
        da_encryption: String::new(),
        dnssec_encryption: String::new(),
        da_ca: String::new(),
        dnssec_ca: String::new(),
    }
}

fn stamp(pid: u32) -> ProcessStamp {
    ProcessStamp {
        pid,
        birth: u64::from(pid) * 100,
        sid: vec![1; 12],
    }
}

fn record(policy: ClientDnsPolicy) -> Record {
    Record {
        version: 1,
        binding: binding(1),
        plan: Plan {
            policy,
            servers: vec![Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(9, 9, 9, 9)],
        },
        helper: stamp(1000),
        digest: [7; 32],
        tag: format!("{TAG_PREFIX}{}", "b".repeat(48)),
        baseline: Vec::new(),
        phase: Phase::Issued(stamp(1001)),
    }
}

fn local(record: &Record) -> LocalRule {
    LocalRule {
        name: GENERATED.into(),
        comment: record.tag.clone(),
        display: DISPLAY_NAME.into(),
        version: 2,
        namespaces: vec![ROOT.into()],
        servers: vec!["1.1.1.1".into(), "9.9.9.9".into()],
        encoding: ENCODING.into(),
        flags: flags(),
    }
}

fn effective(namespace: &str, servers: &[&str]) -> EffectiveRule {
    EffectiveRule {
        namespace: namespace.into(),
        servers: servers.iter().copied().map(str::to_owned).collect(),
        encoding: ENCODING.into(),
        query: "QueryBoth".into(),
        fallback: "FallbackPrivate".into(),
        flags: flags(),
    }
}

#[test]
fn restored_issue_never_redispatches_and_recovers_only_a_unique_full_match() {
    let issued = record(ClientDnsPolicy::ExitOnly);
    assert!(issued.valid_shape());
    assert!(may_issue(None, &issued.binding));
    assert!(!may_issue(Some(&issued), &issued.binding));
    assert!(!may_issue(Some(&issued), &binding(2)));
    assert!(issued.observation(&[]).unwrap().is_none());
    let original = local(&issued);
    assert_eq!(
        issued.observation(std::slice::from_ref(&original)).unwrap(),
        Some(&original)
    );
    let mut duplicate = original.clone();
    duplicate.name = FOREIGN.into();
    assert!(issued.observation(&[original.clone(), duplicate]).is_err());
    let mut modified = original;
    modified.flags.da = Some(true);
    assert!(issued.observation(&[modified]).is_err());
}

#[test]
fn generated_name_replacement_and_new_foreign_root_cannot_satisfy_readback() {
    let mut known = record(ClientDnsPolicy::ExitOnly);
    known.phase = Phase::Known(GENERATED.into());
    let original = local(&known);
    let mut replacement = original.clone();
    replacement.comment = "foreign".into();
    assert!(known.observation(&[replacement.clone()]).is_err());
    replacement.name = FOREIGN.into();
    assert!(
        known
            .observation(std::slice::from_ref(&replacement))
            .unwrap()
            .is_none()
    );
    assert!(current_local(&known, &[original.clone(), replacement]).is_err());
    let mut stolen_tag = original.clone();
    stolen_tag.name = FOREIGN.into();
    assert!(known.observation(&[stolen_tag]).is_err());
    assert_eq!(
        current_local(&known, std::slice::from_ref(&original)).unwrap(),
        &original
    );
}

#[test]
fn effective_root_requires_ordered_servers_and_exact_preserved_splits() {
    let plan = record(ClientDnsPolicy::PreserveSplitDomains).plan;
    let split = effective(".corp.example", &["192.168.1.1"]);
    let exemption = effective("exception.corp.example", &[]);
    let baseline = split_baseline(&plan, vec![split.clone(), exemption.clone()]).unwrap();
    let root = effective(ROOT, &["1.1.1.1", "9.9.9.9"]);
    assert!(
        verify_effective(
            &plan,
            &baseline,
            vec![exemption.clone(), root.clone(), split.clone()]
        )
        .is_ok()
    );
    assert!(verify_effective(&plan, &baseline, vec![root.clone(), split.clone()]).is_err());
    assert!(
        verify_effective(
            &plan,
            &baseline,
            vec![root.clone(), root.clone(), exemption.clone(), split.clone()]
        )
        .is_err()
    );
    let mut reversed = root.clone();
    reversed.servers.reverse();
    assert!(
        verify_effective(
            &plan,
            &baseline,
            vec![reversed, exemption.clone(), split.clone()]
        )
        .is_err()
    );
    let mut incompatible = root;
    incompatible.query = "QueryIPv6Only".into();
    assert!(
        verify_effective(
            &plan,
            &baseline,
            vec![incompatible, exemption, split.clone()]
        )
        .is_err()
    );
    let exit_only = record(ClientDnsPolicy::ExitOnly).plan;
    assert!(split_baseline(&exit_only, vec![split]).is_err());
    assert!(split_baseline(&plan, vec![effective("192.0.2.0/24", &[])]).is_err());
}

#[test]
fn journal_keeps_removal_debt_tied_to_original_generation() {
    let issued = record(ClientDnsPolicy::ExitOnly);
    let mut known = issued.clone();
    known.phase = Phase::Known(GENERATED.into());
    assert!(issued.successor(&known));
    let rule = local(&known);
    let rows = std::slice::from_ref(&rule);
    let prepared = removal_preparation(&known, rows, true).unwrap().unwrap();
    assert!(known.successor(&prepared));
    assert_eq!(
        removal_preparation(&prepared, rows, true).unwrap(),
        Some(prepared.clone())
    );
    let mut removing = prepared.clone();
    removing.phase = Phase::RemoveIssued {
        name: GENERATED.into(),
        attempt: 1,
        worker: stamp(1002),
    };
    assert!(prepared.successor(&removing));
    assert!(!removing.successor(&removing));
    assert!(!may_issue(Some(&removing), &binding(2)));
    assert!(removal_preparation(&removing, rows, false).is_err());
    let mut retired = removing.clone();
    retired.phase = Phase::Retired(Some(FOREIGN.into()));
    assert!(!removing.successor(&retired));
    retired.phase = Phase::Retired(Some(GENERATED.into()));
    assert!(removing.successor(&retired));
    assert!(may_issue(Some(&retired), &binding(2)));
    assert!(!may_issue(Some(&retired), &retired.binding));
    assert!(!retired.successor(&issued));
}

#[test]
fn one_new_removal_attempt_requires_terminal_worker_and_exact_original_row() {
    let mut removing = record(ClientDnsPolicy::ExitOnly);
    removing.phase = Phase::RemoveIssued {
        name: GENERATED.into(),
        attempt: 17,
        worker: stamp(1002),
    };
    let original = local(&removing);
    let exact = std::slice::from_ref(&original);
    assert!(removal_preparation(&removing, &[], false).is_err());
    assert!(removal_preparation(&removing, &[], true).unwrap().is_none());
    let next = removal_preparation(&removing, exact, true)
        .unwrap()
        .unwrap();
    assert_eq!(
        next.phase,
        Phase::RemovePrepared {
            name: GENERATED.into(),
            attempt: 18
        }
    );
    assert!(removing.successor(&next));
    let mut acknowledged = removing.clone();
    acknowledged.phase = Phase::RemoveObserved {
        name: GENERATED.into(),
        attempt: 17,
        result: RemovalResult::NotSubmitted,
    };
    assert!(removing.successor(&acknowledged));
    assert_eq!(
        removal_preparation(&acknowledged, exact, true).unwrap(),
        Some(next.clone())
    );
    acknowledged.phase = Phase::RemoveObserved {
        name: GENERATED.into(),
        attempt: 17,
        result: RemovalResult::Completed,
    };
    assert!(removing.successor(&acknowledged));
    assert!(
        removal_preparation(&acknowledged, &[], true)
            .unwrap()
            .is_none()
    );
    let mut replacement = original;
    replacement.flags.dnssec = Some(true);
    assert!(removal_preparation(&acknowledged, &[replacement], true).is_err());
}

#[test]
fn cleanup_withholds_absence_for_unresolved_issue_policy_lag_or_late_replacement() {
    let mut record = record(ClientDnsPolicy::ExitOnly);
    assert!(verify_absence(&record, &[], &[], &[]).is_err());
    record.phase = Phase::RemoveIssued {
        name: GENERATED.into(),
        attempt: 1,
        worker: stamp(1002),
    };
    let root = effective(ROOT, &["1.1.1.1", "9.9.9.9"]);
    assert!(verify_absence(&record, &[], &[root], &[]).is_err());
    let original = local(&record);
    assert!(verify_absence(&record, std::slice::from_ref(&original), &[], &[]).is_err());
    let mut replacement = original;
    replacement.comment = "foreign".into();
    assert!(verify_absence(&record, &[], &[], &[replacement]).is_err());
    let split = effective(".corp.example", &["192.168.1.1"]);
    assert!(verify_absence(&record, &[], &[split], &[]).is_ok());
}

#[test]
fn durable_prepared_without_native_dispatch_can_retire_but_issued_cannot() {
    let issued = record(ClientDnsPolicy::ExitOnly);
    let mut prepared = issued.clone();
    prepared.phase = Phase::Prepared;
    assert!(prepared.successor(&issued));
    assert!(!issued.successor(&prepared));
    let mut abandoned = prepared.clone();
    abandoned.phase = Phase::Retired(None);
    assert!(prepared.successor(&abandoned));
    assert!(!issued.successor(&abandoned));
    assert!(verify_absence(&prepared, &[], &[], &[]).is_ok());
    assert!(verify_absence(&issued, &[], &[], &[]).is_err());
    let mut declined = issued.clone();
    declined.phase = Phase::NotSubmitted;
    assert!(issued.successor(&declined));
    assert!(declined.successor(&abandoned));
    assert!(verify_absence(&declined, &[], &[effective(ROOT, &["4.4.4.4"])], &[]).is_ok());
    assert!(may_issue(Some(&abandoned), &binding(2)));
}

#[test]
fn local_recovery_uses_original_durable_account_and_exact_app() {
    let mut original = binding(1);
    let account = "a".repeat(64);
    let app = "com.smallthingz.centeral.network";
    original.account_id = account.to_ascii_uppercase();
    original.owner_app_id = app.into();
    assert!(valid_local_scope(&account, app));
    assert!(in_local_scope(&original, &account, app));
    assert!(!in_local_scope(&original, &"b".repeat(64), app));
    assert!(!in_local_scope(
        &original,
        &account,
        "com.smallthingz.centeral.network.qa"
    ));
    assert!(!valid_local_scope("foreign", app));
    assert!(!valid_local_scope(&account, "com.smallthingz.centeral"));
}

#[test]
fn removal_gate_rechecks_current_and_distinguishes_uncertain_delivery() {
    let mut output = Vec::new();
    let mut attempted = false;
    let revoked = release_removal_marker(&mut output, "proof", &|| false, &mut attempted);
    assert_eq!(revoked.unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert!(!attempted);
    assert!(output.is_empty());
    release_removal_marker(&mut output, "proof", &|| true, &mut attempted).unwrap();
    assert!(attempted);
    assert_eq!(output, b"proof\n");

    struct Broken;
    impl io::Write for Broken {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    attempted = false;
    assert!(release_removal_marker(&mut Broken, "proof", &|| true, &mut attempted).is_err());
    assert!(attempted);
}

#[test]
fn connect_never_reconciles_an_outstanding_foreign_generation() {
    let mut current = record(ClientDnsPolicy::ExitOnly);
    let helper = current.helper.clone();
    assert!(activation_record_is_owned(
        Some(&current),
        &current.binding,
        &helper
    ));
    assert!(!activation_record_is_owned(
        Some(&current),
        &current.binding,
        &stamp(1100)
    ));
    assert!(!activation_record_is_owned(
        Some(&current),
        &binding(2),
        &helper
    ));
    current.phase = Phase::RemovePrepared {
        name: GENERATED.into(),
        attempt: 1,
    };
    assert!(!activation_record_is_owned(
        Some(&current),
        &current.binding,
        &helper
    ));
    current.phase = Phase::Retired(Some(GENERATED.into()));
    assert!(!activation_record_is_owned(
        Some(&current),
        &current.binding,
        &helper
    ));
    assert!(activation_record_is_owned(
        Some(&current),
        &binding(2),
        &helper
    ));
}
