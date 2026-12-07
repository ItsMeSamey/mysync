use super::*;
use centeral_sdk::protocol::{AppRegistration, GroupMember, GroupRole, ResourceRegistration};

const APP: &str = "resource-access.test";

// These fixtures use open(), not a started ServiceRuntime: no network or IPC
// producer exists. Retire every owned task set and await the actual storage
// worker completion before a test reopens the same durable directory.
async fn shutdown_fixture(service: CenteralService) {
    assert!(service.network.is_none());
    service.controlled.stop();
    service.relay_tasks.close();
    service.pairing_invite_tasks.close();
    service.controlled.join().await;
    service.relay_tasks.shutdown().await;
    service.pairing_invite_tasks.shutdown().await;
    service
        .backends
        .shutdown()
        .await
        .expect("fixture storage worker shutdown");
    assert!(service.incoming_tunnel_tasks.lock().await.is_empty());
    assert!(service.local_forwards.lock().await.is_empty());
    assert!(service.tunnel_inputs.lock().await.is_empty());
    assert!(service.tunnel_status.lock().await.is_empty());
}

async fn fixture() -> (tempfile::TempDir, CenteralService, ResourceRecord) {
    let temp = tempfile::tempdir().unwrap();
    let service = CenteralService::open(temp.path().to_path_buf()).unwrap();
    assert!(matches!(
        service
            .handle(
                APP,
                Request::RegisterApp(AppRegistration {
                    display_name: "Owned capability fixture".into(),
                    protocols: Vec::new(),
                })
            )
            .await,
        Response::App(_)
    ));
    let Response::Resource(resource) = service
        .handle(
            APP,
            Request::RegisterResource(ResourceRegistration {
                id: "folder".into(),
                display_name: "Folder".into(),
                kind: ResourceKind::KeyValue,
                metadata: BTreeMap::new(),
            }),
        )
        .await
    else {
        panic!("resource registration failed");
    };
    (temp, service, resource)
}

fn request(resource: &ResourceRecord) -> Request {
    Request::GetResourceAccess {
        resource_id: resource.key.resource_id.clone(),
        expected_public_key: resource.public_key.clone(),
    }
}

async fn access(service: &CenteralService, resource: &ResourceRecord) -> ResourceAccessRecord {
    let Response::ResourceAccess(access) = service.handle(APP, request(resource)).await else {
        panic!("capability query failed");
    };
    access
}

#[tokio::test]
async fn access_snapshot_matches_existing_resource_read_and_write_policy() {
    let (_temp, service, resource) = fixture().await;
    let local = service.state.lock().await.local_public_key.clone();
    let remote = "ab".repeat(32);
    let owner_key = resource_entity_id(&resource.key);
    // Real operation guards remain authoritative. A capability query must expose
    // exactly their behavior, including owner-with-spectator-group restrictions.
    for (owner, roles, expected) in [
        (Some(local.clone()), vec![], (true, true)),
        (None, vec![], (true, true)),
        (Some(remote.clone()), vec![], (false, false)),
        (
            Some(remote.clone()),
            vec![GroupRole::Spectator],
            (true, false),
        ),
        (Some(remote.clone()), vec![GroupRole::Member], (true, true)),
        (
            Some(local.clone()),
            vec![GroupRole::Spectator],
            (true, false),
        ),
        (
            Some(remote),
            vec![GroupRole::Spectator, GroupRole::Member],
            (true, true),
        ),
    ] {
        {
            let mut state = service.state.lock().await;
            state.resource_owners.remove(&owner_key);
            if let Some(owner) = owner {
                state.resource_owners.insert(owner_key.clone(), owner);
            }
            state.groups = roles
                .into_iter()
                .enumerate()
                .map(|(index, role)| GroupRecord {
                    id: format!("{:064x}", index + 1),
                    name: "Owned permission fixture".into(),
                    members: vec![GroupMember {
                        public_key: local.clone(),
                        role,
                    }],
                    resources: vec![resource.key.clone()],
                    created_at: 1,
                })
                .collect();
        }
        let actual = access(&service, &resource).await;
        assert_eq!((actual.can_read, actual.can_write), expected);
        assert_eq!(
            actual.can_read,
            service
                .owned_resource(APP, "folder", &[ResourceKind::KeyValue])
                .await
                .is_ok()
        );
        assert_eq!(
            actual.can_write,
            service.ensure_resource_write(&resource).await.is_ok()
        );
        assert_eq!(actual.key, resource.key);
        assert_eq!(actual.public_key, resource.public_key);
    }
    shutdown_fixture(service).await;
}

#[tokio::test]
async fn malformed_membership_grants_nothing_and_revocation_is_visible_immediately() {
    let (_temp, service, resource) = fixture().await;
    let local = service.state.lock().await.local_public_key.clone();
    {
        let mut state = service.state.lock().await;
        state
            .resource_owners
            .insert(resource_entity_id(&resource.key), "ab".repeat(32));
        state.groups = vec![GroupRecord {
            id: "cd".repeat(32),
            name: "Owned malformed fixture".into(),
            members: vec![
                GroupMember {
                    public_key: local.clone(),
                    role: GroupRole::Member,
                },
                GroupMember {
                    public_key: local.clone(),
                    role: GroupRole::Spectator,
                },
            ],
            resources: vec![resource.key.clone()],
            created_at: 1,
        }];
    }
    let denied = access(&service, &resource).await;
    assert!(!denied.can_read && !denied.can_write && denied.grants.is_empty());
    service.state.lock().await.groups[0].members.pop();
    let granted = access(&service, &resource).await;
    assert!(granted.can_read && granted.can_write);
    assert_eq!(
        granted.grants,
        vec![ResourceAccessGrant::Group {
            group_id: "cd".repeat(32),
            role: GroupRole::Member
        }]
    );
    service.state.lock().await.groups[0].members.clear();
    let revoked = access(&service, &resource).await;
    assert!(!revoked.can_read && !revoked.can_write && revoked.grants.is_empty());
    shutdown_fixture(service).await;
}

#[tokio::test]
async fn access_query_is_identity_bound_app_scoped_and_never_mutates_state() {
    let (temp, service, resource) = fixture().await;
    let before = serde_json::to_value(&*service.state.lock().await).unwrap();
    let disk_before = std::fs::read(state_path(temp.path())).unwrap();
    let original = access(&service, &resource).await;
    assert!(original.can_read && original.can_write);
    assert!(
        matches!(service.handle("other.test", request(&resource)).await,
        Response::Error { code, .. } if code == "not_found")
    );
    assert!(matches!(service.handle(APP, Request::GetResourceAccess {
        resource_id: resource.key.resource_id.clone(), expected_public_key: "ef".repeat(32),
    }).await, Response::Error { code, .. } if code == "resource_changed"));
    assert_eq!(
        serde_json::to_value(&*service.state.lock().await).unwrap(),
        before
    );
    assert_eq!(std::fs::read(state_path(temp.path())).unwrap(), disk_before);
    service
        .state
        .lock()
        .await
        .pending_resource_deletions
        .push(resource.key.clone());
    assert!(matches!(service.handle(APP, request(&resource)).await,
        Response::Error { code, .. } if code == "not_found"));
    shutdown_fixture(service).await;
}
