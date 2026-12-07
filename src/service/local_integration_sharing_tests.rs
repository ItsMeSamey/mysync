//! Actual group handlers, policy admission and durable state; no peer network.
use super::*;
use centeral_sdk::protocol::{ExpectedResourceIdentity, ResourceRegistration};

fn approval(
    group: &str,
    revision: &str,
    resources: Vec<ExpectedResourceIdentity>,
    shared: bool,
) -> LocalSharingApproval {
    LocalSharingApproval {
        group_id: group.into(),
        expected_group_revision: revision.into(),
        action: if shared {
            LocalSharingAction::Share
        } else {
            LocalSharingAction::Unshare
        },
        resources,
    }
}
fn narrow(revision: u64, selected: LocalSharingApproval) -> LocalIntegrationPolicy {
    let mut p = policy(revision);
    p.schema_version = 3;
    p.scopes.clear();
    p.resources.clear();
    p.connection_rules.clear();
    p.publication_rules.clear();
    p.sharing_approvals = vec![selected];
    p
}
fn request(selected: &LocalSharingApproval) -> Request {
    match selected.action {
        LocalSharingAction::Share => Request::ShareResourcesIfCurrent {
            group_id: selected.group_id.clone(),
            expected_group_revision: selected.expected_group_revision.clone(),
            resources: selected.resources.clone(),
        },
        LocalSharingAction::Unshare => Request::UnshareResourcesIfCurrent {
            group_id: selected.group_id.clone(),
            expected_group_revision: selected.expected_group_revision.clone(),
            resources: selected.resources.clone(),
        },
    }
}
async fn owner_for(service: &CenteralService, p: &LocalIntegrationPolicy) -> Arc<Owner> {
    service
        .local_integrations
        .apply(service, p.clone())
        .await
        .unwrap();
    service
        .local_integrations
        .admission(
            ACCOUNT,
            &LocalPackageAuthorization {
                principal: p.principal(),
                policy: Some(p.clone()),
            },
        )
        .unwrap()
}
fn scoped(service: &CenteralService, owner: &Arc<Owner>) -> CenteralService {
    let mut service = service.clone();
    service.local_package_principal = Some(owner.policy.principal());
    service.local_package_owner = Some(owner.clone());
    service
}
async fn group_fixture() -> (tempfile::TempDir, CenteralService, LocalSharingApproval) {
    let (tmp, service) = fixture().await;
    let app = principal().package_name;
    assert!(matches!(
        service
            .handle(
                &app,
                Request::RegisterApp(AppRegistration {
                    display_name: "Owned revision sharing".into(),
                    protocols: vec![]
                })
            )
            .await,
        Response::App(_)
    ));
    let mut resources = Vec::new();
    for id in ["files", "index", "settings"] {
        let Response::Resource(record) = service
            .handle(
                &app,
                Request::RegisterResource(ResourceRegistration {
                    id: id.into(),
                    display_name: id.into(),
                    kind: ResourceKind::KeyValue,
                    metadata: BTreeMap::new(),
                }),
            )
            .await
        else {
            panic!("owned resource registration failed");
        };
        resources.push(ExpectedResourceIdentity {
            resource_id: record.key.resource_id,
            expected_public_key: record.public_key,
        });
    }
    let Response::Group(group) = service
        .handle(
            &app,
            Request::CreateGroup {
                name: "Owned revision group".into(),
            },
        )
        .await
    else {
        panic!("owned group creation failed");
    };
    let Response::GroupAccessSnapshot(snapshot) = service
        .handle(
            &app,
            Request::GetGroupAccessSnapshot {
                group_id: group.id.clone(),
            },
        )
        .await
    else {
        panic!("trusted review failed");
    };
    (
        tmp,
        service,
        approval(&group.id, &snapshot.revision, resources, true),
    )
}
async fn snapshot(service: &CenteralService) -> serde_json::Value {
    serde_json::to_value(&*service.state.lock().await).unwrap()
}
fn review_error(response: &Response) -> bool {
    matches!(response, Response::Error { code, .. } if code == "local_integration_review_required")
}

#[test]
fn sharing_policy_wire_is_additive_explicit_and_complete() {
    let resources = vec![
        ExpectedResourceIdentity {
            resource_id: "opaque / id".into(),
            expected_public_key: "e".repeat(64),
        },
        ExpectedResourceIdentity {
            resource_id: "second".into(),
            expected_public_key: "f".repeat(64),
        },
    ];
    let selected = approval("group", "opaque-current-revision", resources, true);
    let p = narrow(1, selected.clone());
    assert!(p.validate().is_ok());
    let encoded = serde_json::to_value(&p).unwrap();
    assert_eq!(encoded["sharing_approvals"][0]["action"], "share");
    assert_eq!(
        serde_json::from_value::<LocalIntegrationPolicy>(encoded.clone()).unwrap(),
        p
    );
    for version in [1, 2] {
        let mut old = encoded.clone();
        old["schema_version"] = version.into();
        old.as_object_mut().unwrap().remove("sharing_approvals");
        let parsed: LocalIntegrationPolicy = serde_json::from_value(old).unwrap();
        assert!(parsed.sharing_approvals.is_empty());
        assert!(parsed.validate().is_ok());
        let mut rebound = p.clone();
        rebound.schema_version = version;
        assert!(rebound.validate().is_err());
    }
    let mut reversed = selected.clone();
    reversed.resources.reverse();
    assert!(classify(&p, &request(&reversed)).is_ok());
    let mut duplicate = p.clone();
    duplicate.sharing_approvals.push(reversed);
    assert!(duplicate.validate().is_err());
    let mut duplicate_resource = p.clone();
    duplicate_resource.sharing_approvals[0]
        .resources
        .push(selected.resources[0].clone());
    assert!(duplicate_resource.validate().is_err());
    let mut unknown_action = encoded;
    unknown_action["sharing_approvals"][0]["action"] = "both".into();
    assert!(serde_json::from_value::<LocalIntegrationPolicy>(unknown_action).is_err());
    assert!(classify(&p, &Request::ListGroups).is_err());
    assert!(
        classify(
            &p,
            &Request::CreateGroup {
                name: "not delegated".into()
            }
        )
        .is_err()
    );
    assert!(
        classify(
            &p,
            &Request::ShareResourceIfCurrent {
                group_id: "group".into(),
                resource_id: selected.resources[0].resource_id.clone(),
                expected_public_key: selected.resources[0].expected_public_key.clone()
            }
        )
        .is_err()
    );
}

#[tokio::test]
async fn exact_bundle_share_and_new_reviewed_unshare_expire_after_actual_commit() {
    let (tmp, service, selected) = group_fixture().await;
    let p = narrow(1, selected.clone());
    let owner = owner_for(&service, &p).await;
    let snapshot_ok = dispatch(
        service.clone(),
        ACCOUNT.into(),
        owner.clone(),
        Request::GetGroupAccessSnapshot {
            group_id: selected.group_id.clone(),
        },
    )
    .await;
    let shared = dispatch(
        service.clone(),
        ACCOUNT.into(),
        owner.clone(),
        request(&selected),
    )
    .await;
    let repeated = dispatch(
        service.clone(),
        ACCOUNT.into(),
        owner.clone(),
        request(&selected),
    )
    .await;
    let expired_snapshot = dispatch(
        service.clone(),
        ACCOUNT.into(),
        owner,
        Request::GetGroupAccessSnapshot {
            group_id: selected.group_id.clone(),
        },
    )
    .await;
    let Response::GroupAccessSnapshot(current) = service
        .handle(
            &p.package_name,
            Request::GetGroupAccessSnapshot {
                group_id: selected.group_id.clone(),
            },
        )
        .await
    else {
        panic!("trusted postcommit review failed");
    };
    let changed = current.revision != selected.expected_group_revision;
    let shared_count = current.group.resources.len();
    let unshare = approval(
        &selected.group_id,
        &current.revision,
        selected.resources.clone(),
        false,
    );
    let next = narrow(2, unshare.clone());
    let owner = owner_for(&service, &next).await;
    let removed = dispatch(service.clone(), ACCOUNT.into(), owner, request(&unshare)).await;
    let empty = service
        .state
        .lock()
        .await
        .groups
        .iter()
        .find(|g| g.id == selected.group_id)
        .unwrap()
        .resources
        .is_empty();
    close(service).await;
    assert!(matches!(snapshot_ok, Response::GroupAccessSnapshot(_)));
    assert_eq!(shared, Response::Applied);
    assert!(review_error(&repeated) && review_error(&expired_snapshot));
    assert!(changed);
    assert_eq!(shared_count, 3);
    assert_eq!(removed, Response::Applied);
    assert!(empty);
    drop(tmp);
}

#[tokio::test]
async fn changed_action_group_revision_and_partial_or_changed_bundle_leave_no_effects() {
    let (tmp, service, selected) = group_fixture().await;
    let p = narrow(1, selected.clone());
    let owner = owner_for(&service, &p).await;
    let before = snapshot(&service).await;
    let disk = std::fs::read(state_path(tmp.path())).unwrap();
    let mut variants = Vec::new();
    let mut changed = selected.clone();
    changed.action = LocalSharingAction::Unshare;
    variants.push(changed);
    let mut changed = selected.clone();
    changed.group_id = "other-group".into();
    variants.push(changed);
    let mut changed = selected.clone();
    changed.expected_group_revision = "different-revision".into();
    variants.push(changed);
    let mut changed = selected.clone();
    changed.resources.pop();
    variants.push(changed);
    let mut changed = selected.clone();
    changed.resources[0].expected_public_key = "f".repeat(64);
    variants.push(changed);
    let mut rejected = true;
    for changed in variants {
        rejected &= review_error(
            &dispatch(
                service.clone(),
                ACCOUNT.into(),
                owner.clone(),
                request(&changed),
            )
            .await,
        );
        // Independently exercise the actual handler boundary, not just classify().
        rejected &= review_error(
            &scoped(&service, &owner)
                .handle(&p.package_name, request(&changed))
                .await,
        );
    }
    let unchanged = before == snapshot(&service).await
        && disk == std::fs::read(state_path(tmp.path())).unwrap();
    close(service).await;
    assert!(rejected && unchanged);
    drop(tmp);
}

#[tokio::test]
async fn admitted_request_rechecks_revision_under_handler_state_lock() {
    let (tmp, service, selected) = group_fixture().await;
    let p = narrow(1, selected.clone());
    let owner = owner_for(&service, &p).await;
    let admitted = classify(&p, &request(&selected)).is_ok();
    let mut state = service.state.lock().await;
    let caller = scoped(&service, &owner);
    let app = p.package_name.clone();
    let pending_request = request(&selected);
    let pending = tokio::spawn(async move { caller.handle(&app, pending_request).await });
    // A same-ID replacement has a different real mutation revision. This is a
    // revision mismatch test, not a claim that the revision is a lifetime token.
    let index = state
        .groups
        .iter()
        .position(|g| g.id == selected.group_id)
        .unwrap();
    let mut replacement = state.groups[index].clone();
    replacement.name = "Replacement while request waits".into();
    replacement.created_at += 1;
    state.groups[index] = replacement;
    CenteralService::touch_group_revision(&mut state, &selected.group_id).unwrap();
    service.persist(&state).unwrap();
    let changed = serde_json::to_value(&*state).unwrap();
    drop(state);
    let disk = std::fs::read(state_path(tmp.path())).unwrap();
    let result = pending.await.unwrap();
    let unchanged = changed == snapshot(&service).await
        && disk == std::fs::read(state_path(tmp.path())).unwrap();
    close(service).await;
    assert!(admitted && review_error(&result) && unchanged);
    drop(tmp);
}

#[tokio::test]
async fn actual_resource_replacement_and_revoked_owner_cannot_use_preclassified_approval() {
    let (tmp, service, selected) = group_fixture().await;
    let p = narrow(1, selected.clone());
    let owner = owner_for(&service, &p).await;
    let admitted = classify(&p, &request(&selected)).is_ok();
    {
        let mut state = service.state.lock().await;
        state
            .resources
            .iter_mut()
            .find(|r| {
                r.key.app_id == p.package_name
                    && r.key.resource_id == selected.resources[0].resource_id
            })
            .unwrap()
            .public_key = "f".repeat(64);
        service.persist(&state).unwrap();
    }
    let before = snapshot(&service).await;
    let changed_key = scoped(&service, &owner)
        .handle(&p.package_name, request(&selected))
        .await;
    let mut revoked = p.clone();
    revoked.revision += 1;
    revoked.status = LocalPolicyStatus::Revoked;
    revoked.sharing_approvals.clear();
    service
        .local_integrations
        .apply(&service, revoked)
        .await
        .unwrap();
    let old_owner = scoped(&service, &owner)
        .handle(&p.package_name, request(&selected))
        .await;
    let unchanged = before == snapshot(&service).await;
    close(service).await;
    assert!(admitted && review_error(&changed_key) && review_error(&old_owner) && unchanged);
    drop(tmp);
}

#[tokio::test]
async fn narrow_approval_never_elevates_account_group_role_and_legacy_admin_stays_explicit() {
    let (tmp, service, selected) = group_fixture().await;
    let mut broad = policy(1);
    broad.scopes = BTreeSet::from([LocalIntegrationScope::GroupAdmin]);
    broad.connection_rules.clear();
    broad.resources = selected
        .resources
        .iter()
        .map(|r| LocalResourceGrant {
            resource_id: r.resource_id.clone(),
            expected_public_key: r.expected_public_key.clone(),
            read: false,
            write: false,
            share: true,
        })
        .collect();
    let owner = owner_for(&service, &broad).await;
    let legacy_allowed = dispatch(service.clone(), ACCOUNT.into(), owner, request(&selected)).await;
    let revision = service.state.lock().await.group_revisions[&selected.group_id].clone();
    let mut selected = approval(&selected.group_id, &revision, selected.resources, false);
    {
        let mut state = service.state.lock().await;
        state
            .groups
            .iter_mut()
            .find(|g| g.id == selected.group_id)
            .unwrap()
            .members[0]
            .role = GroupRole::Spectator;
        CenteralService::touch_group_revision(&mut state, &selected.group_id).unwrap();
        selected.expected_group_revision = state.group_revisions[&selected.group_id].clone();
        service.persist(&state).unwrap();
    }
    let p = narrow(2, selected.clone());
    let owner = owner_for(&service, &p).await;
    let before = snapshot(&service).await;
    let denied = dispatch(service.clone(), ACCOUNT.into(), owner, request(&selected)).await;
    let unchanged = before == snapshot(&service).await;
    close(service).await;
    assert_eq!(legacy_allowed, Response::Applied);
    assert!(matches!(denied, Response::Error { code, .. } if code == "permission_denied"));
    assert!(unchanged);
    drop(tmp);
}

#[tokio::test]
async fn exact_approval_is_additive_and_no_op_does_not_fabricate_consumption() {
    let (tmp, service, selected) = group_fixture().await;
    let mut p = narrow(1, selected.clone());
    p.scopes.insert(LocalIntegrationScope::GroupAdmin);
    let owner = owner_for(&service, &p).await;
    let mut wrong = selected.clone();
    wrong.action = LocalSharingAction::Unshare;
    let wrong_action = dispatch(
        service.clone(),
        ACCOUNT.into(),
        owner.clone(),
        request(&wrong),
    )
    .await;
    let changed = dispatch(service.clone(), ACCOUNT.into(), owner, request(&selected)).await;
    let current_revision = service.state.lock().await.group_revisions[&selected.group_id].clone();
    let no_op = approval(
        &selected.group_id,
        &current_revision,
        selected.resources,
        true,
    );
    let narrow_only = narrow(2, no_op.clone());
    let owner = owner_for(&service, &narrow_only).await;
    let before = snapshot(&service).await;
    let disk = std::fs::read(state_path(tmp.path())).unwrap();
    let first = dispatch(
        service.clone(),
        ACCOUNT.into(),
        owner.clone(),
        request(&no_op),
    )
    .await;
    let second = dispatch(
        service.clone(),
        ACCOUNT.into(),
        owner.clone(),
        request(&no_op),
    )
    .await;
    let reviewed = dispatch(
        service.clone(),
        ACCOUNT.into(),
        owner,
        Request::GetGroupAccessSnapshot {
            group_id: no_op.group_id,
        },
    )
    .await;
    let unchanged = before == snapshot(&service).await
        && disk == std::fs::read(state_path(tmp.path())).unwrap();
    close(service).await;
    assert!(matches!(wrong_action, Response::Error { .. }));
    assert_eq!(changed, Response::Applied);
    assert_eq!(first, Response::Applied);
    assert_eq!(second, Response::Applied);
    assert!(matches!(reviewed, Response::GroupAccessSnapshot(s) if s.revision == current_revision));
    assert!(unchanged);
    drop(tmp);
}

#[tokio::test]
async fn restored_expired_approval_stays_unusable_without_blocking_unrelated_read() {
    let (tmp, service, selected) = group_fixture().await;
    let mut p = narrow(1, selected.clone());
    p.resources.push(LocalResourceGrant {
        resource_id: selected.resources[0].resource_id.clone(),
        expected_public_key: selected.resources[0].expected_public_key.clone(),
        read: true,
        write: false,
        share: false,
    });
    let owner = owner_for(&service, &p).await;
    let shared = dispatch(service.clone(), ACCOUNT.into(), owner, request(&selected)).await;
    // A fresh package-policy registry models acknowledged-policy restoration;
    // the current durable group revision has already advanced independently.
    let restored = Runtime::new();
    let applied = restored.apply(&service, p.clone()).await;
    let owner = restored
        .admission(
            ACCOUNT,
            &LocalPackageAuthorization {
                principal: p.principal(),
                policy: Some(p.clone()),
            },
        )
        .unwrap();
    let read = dispatch(
        service.clone(),
        ACCOUNT.into(),
        owner.clone(),
        Request::GetResourceAccess {
            resource_id: selected.resources[0].resource_id.clone(),
            expected_public_key: selected.resources[0].expected_public_key.clone(),
        },
    )
    .await;
    let old_change = dispatch(service.clone(), ACCOUNT.into(), owner, request(&selected)).await;
    let restored_closed = restored.shutdown().await;
    close(service).await;
    assert_eq!(shared, Response::Applied);
    assert!(applied.is_ok() && restored_closed.is_ok());
    assert!(matches!(read, Response::ResourceAccess(_)));
    assert!(review_error(&old_change));
    drop(tmp);
}
