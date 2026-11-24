//! Explicit, generation-bound review of a complete folder's group grant.
use super::{
    Client, Error, PendingSyncCreation, Result, SyncEngine, SyncMode, SyncSet, centeral_error,
    inspect_sync_bundle, is_hex, storage, sync_bundle_journal,
};
use centeral_sdk::protocol::{ExpectedResourceIdentity, GroupAccessSnapshot, ResourceRecord};
use std::{collections::BTreeSet, fmt, sync::Arc};

/// Public display data only. Group roles apply to every resource in this scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncSharingDescription {
    pub expected_set: SyncSet,
    pub group: GroupAccessSnapshot,
    pub bundle: Vec<ExpectedResourceIdentity>,
}

/// A review is not approval. Callers must consume their UI confirmation once and
/// obtain a fresh review after an error, including an uncertain RPC result.
#[derive(Clone)]
pub struct SyncSharingReview {
    client: Arc<Client>,
    target: SharingTarget,
    intent: SharingIntent,
    description: SyncSharingDescription,
}

#[derive(Clone, Copy)]
enum SharingIntent {
    ConfiguredGrant,
    GroupGrant,
    GroupRevoke,
}

#[derive(Clone)]
enum SharingTarget {
    Active,
    Pending(PendingSyncCreation),
}

impl SyncSharingReview {
    pub fn description(&self) -> &SyncSharingDescription {
        &self.description
    }

    pub fn is_revocation(&self) -> bool {
        matches!(self.intent, SharingIntent::GroupRevoke)
    }

    /// Pending setup remains inactive after a grant. The user separately chooses
    /// Retry setup after all configured group grants have been reviewed.
    pub fn pending_creation(&self) -> Option<&PendingSyncCreation> {
        match &self.target {
            SharingTarget::Active => None,
            SharingTarget::Pending(pending) => Some(pending),
        }
    }
}

impl fmt::Debug for SyncSharingReview {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SyncSharingReview")
            .field("set_id", &self.description.expected_set.id)
            .field("group_id", &self.description.group.group.id)
            .field("bundle_count", &self.description.bundle.len())
            .field("pending_setup", &self.pending_creation().is_some())
            .field("revocation", &self.is_revocation())
            .field("provider", &"<private pinned generation>")
            .finish_non_exhaustive()
    }
}

fn stale() -> Error {
    Error::Centeral("The folder or its sharing access changed. Close this review and review sharing again before confirming.".into())
}

fn validate_group(snapshot: &GroupAccessSnapshot, group_id: &str, account: &str) -> Result<()> {
    if snapshot.group.id != group_id || group_id.is_empty() || snapshot.revision.is_empty() {
        return Err(stale());
    }
    let mut members = BTreeSet::new();
    let mut admin = false;
    for member in &snapshot.group.members {
        if !is_hex(&member.public_key, 64)
            || !members.insert(member.public_key.to_ascii_lowercase())
        {
            return Err(Error::Centeral("This group's member list is ambiguous. Refresh the group before reviewing folder access.".into()));
        }
        if member.public_key.eq_ignore_ascii_case(account) {
            admin = member.role.can_admin();
        }
    }
    if !admin {
        return Err(Error::Centeral(
            "Only a current group admin can share this folder with the group.".into(),
        ));
    }
    let mut scope = BTreeSet::new();
    for key in &snapshot.group.resources {
        if key.app_id.is_empty() || key.resource_id.is_empty() || !scope.insert(key) {
            return Err(Error::Centeral("This group's resource scope is ambiguous. Refresh the group before reviewing folder access.".into()));
        }
    }
    Ok(())
}

fn identities(bundle: Vec<ResourceRecord>) -> Vec<ExpectedResourceIdentity> {
    bundle
        .into_iter()
        .map(|resource| ExpectedResourceIdentity {
            resource_id: resource.key.resource_id,
            expected_public_key: resource.public_key,
        })
        .collect()
}

impl SyncEngine {
    fn sharing_bundle_journal(&self, expected: &SyncSet, bundle: &[ResourceRecord]) -> Result<()> {
        use cap_fs_ext::DirExt;
        // Unlike state_dir(), this does not initialize absent private storage.
        match self.config_root.open_dir_nofollow("state") {
            Ok(state) => sync_bundle_journal::validate_saved_for(
                &state,
                expected,
                bundle,
                self.application_id(),
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    fn sharing_account<'a>(
        &self,
        target: &SharingTarget,
        expected: &'a SyncSet,
        group_id: &str,
        intent: SharingIntent,
    ) -> Result<&'a str> {
        match target {
            SharingTarget::Active => {
                self.require_no_staged_creation(&expected.id)?;
                let matching: Vec<_> = self
                    .config
                    .sets
                    .iter()
                    .filter(|set| set.id == expected.id)
                    .collect();
                if matching.len() != 1 || !matching[0].same_sharing_configuration(expected) {
                    return Err(stale());
                }
            }
            SharingTarget::Pending(pending) => {
                if !pending.ready_for_sharing() || pending.set != *expected {
                    return Err(stale());
                }
                self.validate_pending_creation(pending)?;
            }
        }
        if !matches!(intent, SharingIntent::GroupRevoke) && !expected.mode.publishes() {
            return Err(Error::Centeral("Receive-only folders cannot grant group access. Change the folder's mode before reviewing a new grant; existing group access can still be revoked.".into()));
        }
        if group_id.is_empty()
            || (matches!(intent, SharingIntent::ConfiguredGrant)
                && expected
                    .group_ids
                    .iter()
                    .filter(|id| id.as_str() == group_id)
                    .count()
                    != 1)
        {
            return Err(stale());
        }
        expected
            .account_id
            .as_deref()
            .ok_or(Error::UnconfirmedAccount)
    }

    /// Reads existing identities and group access without registering resources,
    /// changing the saved attachment, or granting access.
    pub async fn review_sharing(
        &mut self,
        expected: &SyncSet,
        group_id: &str,
    ) -> Result<SyncSharingReview> {
        self.review_sharing_target(
            SharingTarget::Active,
            SharingIntent::ConfiguredGrant,
            expected,
            group_id,
        )
        .await
    }

    /// Reviews an explicit grant to any current admin group without changing
    /// the attachment's configured groups or starting synchronization.
    pub async fn review_group_sharing(
        &mut self,
        expected: &SyncSet,
        group_id: &str,
    ) -> Result<SyncSharingReview> {
        self.review_sharing_target(
            SharingTarget::Active,
            SharingIntent::GroupGrant,
            expected,
            group_id,
        )
        .await
    }

    /// Reviews removal of this complete bundle from one current admin group.
    /// Other groups, resources, and member roles are not changed.
    pub async fn review_group_unsharing(
        &mut self,
        expected: &SyncSet,
        group_id: &str,
    ) -> Result<SyncSharingReview> {
        self.review_sharing_target(
            SharingTarget::Active,
            SharingIntent::GroupRevoke,
            expected,
            group_id,
        )
        .await
    }

    /// Reviews a complete Ready setup without exposing it to active/legacy sync.
    pub async fn review_pending_sharing(
        &mut self,
        expected: &PendingSyncCreation,
        group_id: &str,
    ) -> Result<SyncSharingReview> {
        self.review_sharing_target(
            SharingTarget::Pending(expected.clone()),
            SharingIntent::ConfiguredGrant,
            &expected.set,
            group_id,
        )
        .await
    }

    async fn review_sharing_target(
        &mut self,
        target: SharingTarget,
        intent: SharingIntent,
        expected: &SyncSet,
        group_id: &str,
    ) -> Result<SyncSharingReview> {
        let _lock = storage::lock(&self.config_root)?;
        self.reload_config()?;
        let account = self.sharing_account(&target, expected, group_id, intent)?;
        let client = self.checked_client(account).await?;
        let group = client
            .group_access_snapshot(group_id)
            .await
            .map_err(centeral_error)?;
        validate_group(&group, group_id, account)?;
        // This accessor checks all three existing kinds/metadata/keys and read
        // access. Sharing must never implicitly create a missing resource.
        let records = inspect_sync_bundle(&client, expected, SyncMode::ReceiveOnly).await?;
        self.sharing_bundle_journal(expected, &records)?;
        let bundle = identities(records);
        Ok(SyncSharingReview {
            client: Arc::new(client),
            target,
            intent,
            description: SyncSharingDescription {
                expected_set: expected.clone(),
                group,
                bundle,
            },
        })
    }

    /// Applies exactly the reviewed bundle with one atomic compare-and-set RPC.
    /// No refresh-and-retry follows an RPC failure or ambiguous result.
    pub async fn apply_sharing(&mut self, review: &SyncSharingReview) -> Result<()> {
        if review.client.app_id() != self.application_id() {
            return Err(Error::Centeral("This sharing review belongs to a different application. Review sharing from this application.".into()));
        }
        let _lock = storage::lock(&self.config_root)?;
        self.reload_config()?;
        let description = review.description();
        let expected = &description.expected_set;
        let group_id = &description.group.group.id;
        let account = self.sharing_account(&review.target, expected, group_id, review.intent)?;
        let client = self.checked_client(account).await?;
        if client.app_id() != review.client.app_id()
            || !client.shares_pinned_provider_generation(&review.client)
        {
            return Err(stale());
        }
        let group = client
            .group_access_snapshot(group_id)
            .await
            .map_err(centeral_error)?;
        validate_group(&group, group_id, account)?;
        if group != description.group {
            return Err(stale());
        }
        let records = inspect_sync_bundle(&client, expected, SyncMode::ReceiveOnly).await?;
        self.sharing_bundle_journal(expected, &records)?;
        let bundle = identities(records);
        if bundle != description.bundle {
            return Err(stale());
        }
        if review.is_revocation() {
            client
                .unshare_resources_if_current(
                    group_id,
                    &description.group.revision,
                    &description.bundle,
                )
                .await
                .map_err(centeral_error)
        } else {
            client
                .share_resources_if_current(
                    group_id,
                    &description.group.revision,
                    &description.bundle,
                )
                .await
                .map_err(centeral_error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::{
        ConnectionPolicy, GroupMember, GroupRecord, GroupRole, Request, ResourceAccessRecord,
        ResourceKey, ResourceKind, Response,
    };
    use std::sync::Mutex;

    fn snapshot(account: &str) -> GroupAccessSnapshot {
        GroupAccessSnapshot {
            group: GroupRecord {
                id: "fixture-group".into(),
                name: "Owned fixture".into(),
                members: vec![GroupMember {
                    public_key: account.into(),
                    role: GroupRole::Admin,
                }],
                resources: vec![ResourceKey {
                    app_id: "other-app".into(),
                    resource_id: "existing-resource".into(),
                }],
                created_at: 0,
            },
            revision: "opaque-revision-1".into(),
        }
    }

    #[test]
    fn review_rejects_ambiguous_members_scope_and_non_admin() {
        let account = "ab".repeat(32);
        let good = snapshot(&account);
        assert!(validate_group(&good, "fixture-group", &account).is_ok());
        let mut duplicate = good.clone();
        duplicate.group.members.push(GroupMember {
            public_key: account.to_uppercase(),
            role: GroupRole::Spectator,
        });
        assert!(validate_group(&duplicate, "fixture-group", &account).is_err());
        let mut duplicate_scope = good.clone();
        duplicate_scope
            .group
            .resources
            .push(duplicate_scope.group.resources[0].clone());
        assert!(validate_group(&duplicate_scope, "fixture-group", &account).is_err());
        for role in [GroupRole::Member, GroupRole::Spectator] {
            let mut changed = good.clone();
            changed.group.members[0].role = role;
            assert!(validate_group(&changed, "fixture-group", &account).is_err());
        }
        let mut empty_revision = good.clone();
        empty_revision.revision.clear();
        assert!(validate_group(&empty_revision, "fixture-group", &account).is_err());
        assert!(validate_group(&good, "different-group", &account).is_err());
    }

    #[derive(Clone)]
    struct Fixture(Arc<Mutex<FixtureState>>);
    struct FixtureState {
        account: String,
        group: GroupAccessSnapshot,
        resources: Vec<ResourceRecord>,
        grants: Vec<(String, String, Vec<ExpectedResourceIdentity>)>,
        reject_grant: bool,
        allow_setup: bool,
        app_registrations: usize,
        unexpected: usize,
    }
    impl centeral_sdk::Handler for Fixture {
        async fn handle(&self, app_id: &str, request: Request) -> Response {
            let mut state = self.0.lock().unwrap();
            assert_eq!(app_id, super::super::APP_ID);
            match request {
                Request::Ping => Response::Pong,
                Request::GetIdentity => Response::Identity {
                    public_key: state.account.clone(),
                    connection_policy: ConnectionPolicy::Open,
                },
                Request::ListGroups => Response::Groups(vec![state.group.group.clone()]),
                Request::RegisterApp(registration) if state.allow_setup => {
                    state.app_registrations += 1;
                    Response::App(centeral_sdk::protocol::AppRecord {
                        id: app_id.into(),
                        display_name: registration.display_name,
                        protocols: registration.protocols,
                    })
                }
                Request::GetGroupAccessSnapshot { group_id }
                    if group_id == state.group.group.id =>
                {
                    Response::GroupAccessSnapshot(state.group.clone())
                }
                Request::ListResources => Response::Resources(state.resources.clone()),
                Request::GetResourceAccess {
                    resource_id,
                    expected_public_key,
                } => {
                    let found = state
                        .resources
                        .iter()
                        .find(|record| {
                            record.key.resource_id == resource_id
                                && record.public_key == expected_public_key
                        })
                        .unwrap();
                    Response::ResourceAccess(ResourceAccessRecord {
                        key: found.key.clone(),
                        public_key: found.public_key.clone(),
                        can_read: true,
                        can_write: true,
                        grants: vec![],
                    })
                }
                Request::ShareResourcesIfCurrent {
                    group_id,
                    expected_group_revision,
                    resources,
                } => {
                    state
                        .grants
                        .push((group_id, expected_group_revision, resources));
                    if state.reject_grant {
                        Response::Error {
                            code: "fixture_ambiguous".into(),
                            message: "Owned fixture grant response rejected".into(),
                        }
                    } else {
                        Response::Applied
                    }
                }
                _ => {
                    state.unexpected += 1;
                    Response::Error {
                        code: "fixture_unexpected".into(),
                        message: "Unexpected mutation or request".into(),
                    }
                }
            }
        }
    }

    fn resources(set: &SyncSet) -> Vec<ResourceRecord> {
        use super::super::{
            APP_ID, entries_resource, files_resource, manifest_resource, resource_metadata,
        };
        [
            (files_resource(&set.id), ResourceKind::Hyperdrive),
            (manifest_resource(&set.id), ResourceKind::KeyValue),
            (entries_resource(&set.id), ResourceKind::AppendOnlyLog),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (id, kind))| ResourceRecord {
            key: ResourceKey {
                app_id: APP_ID.into(),
                resource_id: id,
            },
            display_name: set.name.clone(),
            kind,
            public_key: format!("{:02x}", index + 1).repeat(32),
            metadata: resource_metadata(set),
        })
        .collect()
    }

    type GroupMutation = (bool, String, String, Vec<ExpectedResourceIdentity>);

    #[derive(Clone)]
    struct GroupFixture {
        inner: Fixture,
        mutations: Arc<Mutex<Vec<GroupMutation>>>,
    }

    impl GroupFixture {
        fn mutate(
            &self,
            app_id: &str,
            revoke: bool,
            group_id: String,
            revision: String,
            resources: Vec<ExpectedResourceIdentity>,
        ) -> Response {
            assert_eq!(app_id, super::super::APP_ID);
            let mut state = self.inner.0.lock().unwrap();
            self.mutations.lock().unwrap().push((
                revoke,
                group_id.clone(),
                revision.clone(),
                resources.clone(),
            ));
            let expected = identities(state.resources.clone());
            if state.reject_grant
                || group_id != state.group.group.id
                || revision != state.group.revision
                || resources != expected
            {
                return Response::Error {
                    code: "fixture_compare_or_reply_failed".into(),
                    message: "Owned fixture mutation rejected".into(),
                };
            }
            let keys: Vec<_> = state.resources.iter().map(|r| r.key.clone()).collect();
            if revoke {
                state
                    .group
                    .group
                    .resources
                    .retain(|key| !keys.contains(key));
            } else {
                for key in keys {
                    if !state.group.group.resources.contains(&key) {
                        state.group.group.resources.push(key);
                    }
                }
            }
            state.group.revision.push('+');
            Response::Applied
        }
    }

    impl centeral_sdk::Handler for GroupFixture {
        async fn handle(&self, app_id: &str, request: Request) -> Response {
            match request {
                Request::ShareResourcesIfCurrent {
                    group_id,
                    expected_group_revision,
                    resources,
                } => self.mutate(app_id, false, group_id, expected_group_revision, resources),
                Request::UnshareResourcesIfCurrent {
                    group_id,
                    expected_group_revision,
                    resources,
                } => self.mutate(app_id, true, group_id, expected_group_revision, resources),
                request => centeral_sdk::Handler::handle(&self.inner, app_id, request).await,
            }
        }
    }

    #[tokio::test]
    async fn explicit_group_grant_and_revoke_preserve_attachment_and_use_exact_bundle() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let endpoint = root.join("endpoint.json");
        let account = "ab".repeat(32);
        std::fs::create_dir(root.join("documents")).unwrap();
        let marker = root.join("documents/owned.txt");
        std::fs::write(&marker, b"owned folder bytes").unwrap();
        let set: SyncSet = serde_json::from_value(serde_json::json!({
            "id": "11".repeat(16), "name": "Existing fixture", "local_root": root.join("documents"),
            "account_id": account, "group_ids": [], "mode": "send_receive",
            "resource_creation_pending": false,
        }))
        .unwrap();
        let mut engine =
            SyncEngine::open_with_endpoint(root.join("config"), endpoint.clone()).unwrap();
        engine.config.sets.push(set.clone());
        engine.persist_config().unwrap();
        let before = std::fs::read(root.join("config/config.json")).unwrap();
        let mut group = snapshot(&account);
        group.group.members.extend([
            GroupMember {
                public_key: "cd".repeat(32),
                role: GroupRole::Member,
            },
            GroupMember {
                public_key: "ef".repeat(32),
                role: GroupRole::Spectator,
            },
        ]);
        let state = Arc::new(Mutex::new(FixtureState {
            account: account.clone(),
            group,
            resources: resources(&set),
            grants: vec![],
            reject_grant: false,
            allow_setup: false,
            app_registrations: 0,
            unexpected: 0,
        }));
        let mutations = Arc::new(Mutex::new(Vec::new()));
        let server = centeral_sdk::Server::bind(
            &endpoint,
            GroupFixture {
                inner: Fixture(state.clone()),
                mutations: mutations.clone(),
            },
        )
        .await
        .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let mut server_task = tokio::spawn(server.run_until(async move {
            let _ = stopped.await;
        }));
        let task_state = state.clone();
        let calls = mutations.clone();
        let mut task = tokio::spawn(async move {
            // Configured setup review still cannot turn an arbitrary group into
            // a configured grant; only the explicit active-folder API can.
            assert!(engine.review_sharing(&set, "fixture-group").await.is_err());
            let original = task_state.lock().unwrap().group.clone();
            let original_resources = task_state.lock().unwrap().resources.clone();
            let grant = engine
                .review_group_sharing(&set, "fixture-group")
                .await
                .unwrap();
            assert!(!grant.is_revocation());
            assert!(grant.pending_creation().is_none());
            assert_eq!(
                grant.description().bundle,
                identities(original_resources.clone())
            );
            assert!(calls.lock().unwrap().is_empty());
            // Both new intents retain all existing mode and saved-set guards.
            let mut stale_set = set.clone();
            stale_set.name.push_str(" changed");
            assert!(
                engine
                    .review_group_sharing(&stale_set, "fixture-group")
                    .await
                    .is_err()
            );
            assert!(
                engine
                    .review_group_unsharing(&stale_set, "fixture-group")
                    .await
                    .is_err()
            );
            task_state.lock().unwrap().group.revision.push_str(" stale");
            assert!(engine.apply_sharing(&grant).await.is_err());
            task_state.lock().unwrap().group = original.clone();
            task_state.lock().unwrap().resources[0].public_key = "cd".repeat(32);
            assert!(engine.apply_sharing(&grant).await.is_err());
            task_state.lock().unwrap().resources = original_resources.clone();
            for role in [GroupRole::Member, GroupRole::Spectator] {
                task_state.lock().unwrap().group.group.members[0].role = role;
                assert!(
                    engine
                        .review_group_sharing(&set, "fixture-group")
                        .await
                        .is_err()
                );
                assert!(
                    engine
                        .review_group_unsharing(&set, "fixture-group")
                        .await
                        .is_err()
                );
            }
            task_state.lock().unwrap().group = original.clone();
            assert!(
                calls.lock().unwrap().is_empty(),
                "stale reviews never dispatch"
            );
            engine.apply_sharing(&grant).await.unwrap();
            assert_eq!(
                calls.lock().unwrap().as_slice(),
                &[(
                    false,
                    "fixture-group".into(),
                    original.revision.clone(),
                    grant.description().bundle.clone(),
                )]
            );

            // Projection after reopening comes from current group resources,
            // even though the saved attachment still has no configured groups.
            drop(engine);
            let mut reopened =
                SyncEngine::open_with_endpoint(root.join("config"), endpoint).unwrap();
            assert_eq!(reopened.sets(), std::slice::from_ref(&set));
            let revoke = reopened
                .review_group_unsharing(&set, "fixture-group")
                .await
                .unwrap();
            assert!(revoke.is_revocation());
            assert_eq!(
                revoke.description().group.group.members,
                original.group.members
            );
            assert_eq!(revoke.description().group.group.resources.len(), 4);
            assert_eq!(
                std::fs::read(root.join("config/config.json")).unwrap(),
                before
            );
            task_state.lock().unwrap().group.revision.push_str(" stale");
            assert!(reopened.apply_sharing(&revoke).await.is_err());
            task_state.lock().unwrap().group = revoke.description().group.clone();
            task_state.lock().unwrap().resources[1].public_key = "ef".repeat(32);
            assert!(reopened.apply_sharing(&revoke).await.is_err());
            task_state.lock().unwrap().resources = original_resources.clone();
            assert_eq!(calls.lock().unwrap().len(), 1);

            // A partial grant is repaired with one full three-resource CAS.
            {
                let mut state = task_state.lock().unwrap();
                state.group.group.resources = original.group.resources.clone();
                state
                    .group
                    .group
                    .resources
                    .push(original_resources[0].key.clone());
                state.group.revision.push('+');
            }
            let partial = reopened
                .review_group_sharing(&set, "fixture-group")
                .await
                .unwrap();
            reopened.apply_sharing(&partial).await.unwrap();
            assert_eq!(task_state.lock().unwrap().group.group.resources.len(), 4);
            assert_eq!(calls.lock().unwrap()[1].3, grant.description().bundle);

            // Revoke also accepts a partial grant and removes only this bundle.
            {
                let mut state = task_state.lock().unwrap();
                state
                    .group
                    .group
                    .resources
                    .retain(|key| key != &original_resources[1].key);
                state.group.revision.push('+');
            }
            let revoke = reopened
                .review_group_unsharing(&set, "fixture-group")
                .await
                .unwrap();
            reopened.apply_sharing(&revoke).await.unwrap();
            assert_eq!(
                calls.lock().unwrap()[2],
                (
                    true,
                    "fixture-group".into(),
                    revoke.description().group.revision.clone(),
                    grant.description().bundle.clone(),
                )
            );
            assert_eq!(
                task_state.lock().unwrap().group.group.resources,
                original.group.resources
            );
            assert_eq!(
                task_state.lock().unwrap().group.group.members,
                original.group.members
            );

            // A failed/uncertain RPC is returned once without automatic retry.
            let failed = reopened
                .review_group_sharing(&set, "fixture-group")
                .await
                .unwrap();
            task_state.lock().unwrap().reject_grant = true;
            assert!(reopened.apply_sharing(&failed).await.is_err());
            assert_eq!(calls.lock().unwrap().len(), 4);
            let failed_revoke = reopened
                .review_group_unsharing(&set, "fixture-group")
                .await
                .unwrap();
            assert!(reopened.apply_sharing(&failed_revoke).await.is_err());
            assert_eq!(calls.lock().unwrap().len(), 5);
            assert_eq!(
                std::fs::read(root.join("config/config.json")).unwrap(),
                before
            );
            assert_eq!(std::fs::read(&marker).unwrap(), b"owned folder bytes");
            {
                let observed = task_state.lock().unwrap();
                assert_eq!(observed.app_registrations, 0);
                assert_eq!(observed.unexpected, 0);
                assert!(observed.grants.is_empty(), "no legacy grant path");
            }
            reopened.config.sets[0].mode = SyncMode::ReceiveOnly;
            reopened.config.sets_version = 2;
            reopened.persist_config().unwrap();
            let receiving = reopened.sets()[0].clone();
            let receiving_bytes = std::fs::read(root.join("config/config.json")).unwrap();
            assert!(
                reopened
                    .review_group_sharing(&receiving, "fixture-group")
                    .await
                    .is_err()
            );
            {
                let mut state = task_state.lock().unwrap();
                state.reject_grant = false;
                state
                    .group
                    .group
                    .resources
                    .extend(original_resources.iter().map(|r| r.key.clone()));
                state.group.revision.push('+');
            }
            let receiving_revoke = reopened
                .review_group_unsharing(&receiving, "fixture-group")
                .await
                .unwrap();
            assert!(receiving_revoke.is_revocation());
            assert_eq!(
                calls.lock().unwrap().len(),
                5,
                "review does not mutate access"
            );
            reopened.apply_sharing(&receiving_revoke).await.unwrap();
            assert_eq!(
                calls.lock().unwrap()[5],
                (
                    true,
                    "fixture-group".into(),
                    receiving_revoke.description().group.revision.clone(),
                    grant.description().bundle.clone(),
                )
            );
            assert_eq!(reopened.sets(), std::slice::from_ref(&receiving));
            assert_eq!(
                task_state.lock().unwrap().group.group.resources,
                original.group.resources
            );
            assert_eq!(
                task_state.lock().unwrap().group.group.members,
                original.group.members
            );
            assert_eq!(std::fs::read(&marker).unwrap(), b"owned folder bytes");
            assert_eq!(
                std::fs::read(root.join("config/config.json")).unwrap(),
                receiving_bytes
            );
            reopened.config.sets[0].mode = SyncMode::SendOnly;
            reopened.persist_config().unwrap();
            let sending = reopened.sets()[0].clone();
            assert!(
                reopened
                    .review_group_sharing(&sending, "fixture-group")
                    .await
                    .is_ok()
            );
            assert!(
                reopened
                    .review_group_unsharing(&sending, "fixture-group")
                    .await
                    .is_ok()
            );
            assert_eq!(
                calls.lock().unwrap().len(),
                6,
                "mode reviews never dispatch"
            );
        });
        let exercise = tokio::time::timeout(std::time::Duration::from_secs(30), &mut task).await;
        if exercise.is_err() {
            task.abort();
            let _ = task.await;
        }
        let _ = stop.send(());
        let shutdown =
            tokio::time::timeout(std::time::Duration::from_secs(3), &mut server_task).await;
        let forced_shutdown = if shutdown.is_err() {
            server_task.abort();
            Some(server_task.await)
        } else {
            None
        };
        if !matches!(exercise, Ok(Ok(()))) || !matches!(shutdown, Ok(Ok(Ok(())))) {
            let preserved = directory.keep();
            panic!(
                "owned group sharing fixture failed; exercise={exercise:?}; normal_shutdown={shutdown:?}; abort_join={forced_shutdown:?}; evidence retained at {}",
                preserved.display()
            );
        }
        assert_eq!(state.lock().unwrap().unexpected, 0);
    }

    #[test]
    fn sharing_journal_check_does_not_create_missing_state() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let engine = SyncEngine::open(root.join("config")).unwrap();
        let set: SyncSet = serde_json::from_value(serde_json::json!({
            "id": "11".repeat(16), "name": "Fixture", "local_root": root.join("documents"),
        }))
        .unwrap();
        let state = root.join("config/state");
        assert!(!state.exists());
        engine
            .sharing_bundle_journal(&set, &resources(&set))
            .unwrap();
        assert!(
            !state.exists(),
            "read-only journal inspection must not initialize state"
        );
        #[cfg(unix)]
        {
            let unrelated = root.join("unrelated");
            std::fs::create_dir(&unrelated).unwrap();
            std::os::unix::fs::symlink(&unrelated, &state).unwrap();
            assert!(
                engine
                    .sharing_bundle_journal(&set, &resources(&set))
                    .is_err()
            );
            assert!(std::fs::read_dir(&unrelated).unwrap().next().is_none());
        }
    }

    #[tokio::test]
    async fn sharing_review_guards_exact_state_and_emits_only_one_atomic_bundle() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let endpoint = root.join("endpoint.json");
        let account = "ab".repeat(32);
        let mut engine =
            SyncEngine::open_with_endpoint(root.join("config"), endpoint.clone()).unwrap();
        engine
            .add_set(
                "Fixture documents",
                root.join("documents"),
                vec!["fixture-group".into()],
            )
            .unwrap();
        engine.config.sets[0].account_id = Some(account.clone());
        engine.persist_config().unwrap();
        let expected = engine.sets()[0].clone();
        let state = Arc::new(Mutex::new(FixtureState {
            account: account.clone(),
            group: snapshot(&account),
            resources: resources(&expected),
            grants: vec![],
            reject_grant: false,
            allow_setup: false,
            app_registrations: 0,
            unexpected: 0,
        }));
        let server = centeral_sdk::Server::bind(&endpoint, Fixture(state.clone()))
            .await
            .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let mut server_task = tokio::spawn(server.run_until(async {
            let _ = stopped.await;
        }));
        let replacement_endpoint = root.join("replacement-endpoint.json");
        let replacement = centeral_sdk::Server::bind(&replacement_endpoint, Fixture(state.clone()))
            .await
            .unwrap();
        let (stop_replacement, replacement_stopped) = tokio::sync::oneshot::channel::<()>();
        let mut replacement_task = tokio::spawn(replacement.run_until(async {
            let _ = replacement_stopped.await;
        }));
        let task_state = state.clone();
        let task = tokio::spawn(async move {
            let before = std::fs::read(root.join("config/config.json")).unwrap();
            let review = engine
                .review_sharing(&expected, "fixture-group")
                .await
                .unwrap();
            assert!(task_state.lock().unwrap().grants.is_empty());
            assert_eq!(review.description().expected_set, expected);
            assert_eq!(review.description().bundle.len(), 3);
            assert_eq!(
                std::fs::read(root.join("config/config.json")).unwrap(),
                before
            );
            let endpoint_record: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&endpoint).unwrap()).unwrap();
            assert!(!format!("{review:?}").contains(endpoint_record["token"].as_str().unwrap()));

            // Explicit test setup binds the already-reviewed existing bundle.
            // A later review must not bless a replacement key over this journal.
            {
                let _lock = storage::lock(&engine.config_root).unwrap();
                let state_dir = engine.state_dir().unwrap();
                let mut journal =
                    sync_bundle_journal::BundleJournal::open(&state_dir, &expected).unwrap();
                let bundle = task_state
                    .lock()
                    .unwrap()
                    .resources
                    .iter()
                    .map(|record| (record.key.resource_id.clone(), record.clone()))
                    .collect();
                journal.record_bundle(&state_dir, &bundle).unwrap();
            }
            let journal_path = root
                .join("config/state")
                .join(format!("{}.bundle.json", expected.id));
            let journal_before = std::fs::read(&journal_path).unwrap();

            // Every attachment configuration field remains part of the reviewed origin.
            for field in 0..7 {
                let mut changed = expected.clone();
                match field {
                    0 => {
                        changed.id = if changed.id == "c".repeat(32) {
                            "d".repeat(32)
                        } else {
                            "c".repeat(32)
                        }
                    }
                    1 => changed.name.push_str(" renamed"),
                    2 => changed.local_root.push("different-root"),
                    3 => changed.account_id = Some("ef".repeat(32)),
                    4 => {
                        let added = "ef".repeat(32);
                        assert!(!changed.group_ids.contains(&added));
                        changed.group_ids.push(added);
                    }
                    5 => changed.enabled = !changed.enabled,
                    6 => changed.resource_creation_pending = !changed.resource_creation_pending,
                    _ => unreachable!(),
                }
                engine.config.sets[0] = changed;
                engine.persist_config().unwrap();
                assert!(
                    engine.apply_sharing(&review).await.is_err(),
                    "changed folder field {field}"
                );
                assert!(task_state.lock().unwrap().grants.is_empty());
                engine.config.sets[0] = expected.clone();
                engine.persist_config().unwrap();
            }
            let original_group = task_state.lock().unwrap().group.clone();
            let original_resources = task_state.lock().unwrap().resources.clone();
            task_state
                .lock()
                .unwrap()
                .group
                .group
                .name
                .push_str(" changed");
            assert!(engine.apply_sharing(&review).await.is_err());
            task_state.lock().unwrap().group = original_group.clone();
            task_state
                .lock()
                .unwrap()
                .group
                .revision
                .push_str(" changed");
            assert!(engine.apply_sharing(&review).await.is_err());
            task_state.lock().unwrap().group = original_group.clone();
            task_state
                .lock()
                .unwrap()
                .group
                .group
                .resources
                .push(ResourceKey {
                    app_id: "new-app".into(),
                    resource_id: "new-scope".into(),
                });
            assert!(engine.apply_sharing(&review).await.is_err());
            task_state.lock().unwrap().group = original_group.clone();
            task_state.lock().unwrap().resources[0].public_key = "cd".repeat(32);
            assert!(engine.apply_sharing(&review).await.is_err());
            assert!(
                engine
                    .review_sharing(&expected, "fixture-group")
                    .await
                    .is_err(),
                "a fresh review must not replace a saved bundle identity"
            );
            assert_eq!(
                std::fs::read(&journal_path).unwrap(),
                journal_before,
                "rejected review must retain the saved resource identity journal"
            );
            task_state.lock().unwrap().resources = original_resources.clone();
            task_state.lock().unwrap().resources.pop();
            assert!(
                engine
                    .review_sharing(&expected, "fixture-group")
                    .await
                    .is_err()
            );
            task_state.lock().unwrap().resources = original_resources;
            task_state.lock().unwrap().account = "ef".repeat(32);
            assert!(engine.apply_sharing(&review).await.is_err());
            task_state.lock().unwrap().account = account;
            engine.config.sets[0].mode = SyncMode::ReceiveOnly;
            // Match the normal mode setter's directional-mode storage transition.
            engine.config.sets_version = 2;
            engine.persist_config().unwrap();
            assert!(engine.apply_sharing(&review).await.is_err());
            let receiving = engine.config.sets[0].clone();
            assert!(
                engine
                    .review_sharing(&receiving, "fixture-group")
                    .await
                    .is_err()
            );
            engine.config.sets[0] = expected.clone();
            engine.persist_config().unwrap();
            // A successful run can advance these records while review is open.
            // Sharing must retain the latest records rather than rewriting the reviewed copy.
            engine.config.sets[0].last_sync_ms = Some(123);
            engine.config.sets[0]
                .preserved_copies
                .push("retained-conflict-copy.txt".into());
            engine.persist_config().unwrap();
            let latest = engine.config.sets[0].clone();
            // Directional-mode configuration may deliberately retain its newer
            // format after returning to SendReceive. Measure only grant effects.
            let before_apply = std::fs::read(root.join("config/config.json")).unwrap();
            engine.endpoint_path = Some(replacement_endpoint);
            assert!(
                engine.apply_sharing(&review).await.is_err(),
                "same account at a different Provider generation must not inherit approval"
            );
            engine.endpoint_path = Some(endpoint);
            assert!(task_state.lock().unwrap().grants.is_empty());

            engine.apply_sharing(&review).await.unwrap();
            assert_eq!(engine.sets()[0], latest);
            {
                let observed = task_state.lock().unwrap();
                assert_eq!(
                    observed.grants,
                    vec![(
                        "fixture-group".into(),
                        original_group.revision,
                        review.description().bundle.clone()
                    )]
                );
                assert_eq!(observed.unexpected, 0);
            }
            let fresh = engine
                .review_sharing(&expected, "fixture-group")
                .await
                .unwrap();
            task_state.lock().unwrap().reject_grant = true;
            assert!(engine.apply_sharing(&fresh).await.is_err());
            assert_eq!(
                task_state.lock().unwrap().grants.len(),
                2,
                "one failed RPC; no retry or legacy grant"
            );
            assert_eq!(
                std::fs::read(root.join("config/config.json")).unwrap(),
                before_apply
            );
        });
        let mut task = task;
        let exercise = tokio::time::timeout(std::time::Duration::from_secs(30), &mut task).await;
        if exercise.is_err() {
            task.abort();
            let _ = task.await;
        }
        let _ = stop.send(());
        let _ = stop_replacement.send(());
        let shutdown =
            tokio::time::timeout(std::time::Duration::from_secs(3), &mut server_task).await;
        if shutdown.is_err() {
            server_task.abort();
            let _ = server_task.await;
        }
        let replacement_shutdown =
            tokio::time::timeout(std::time::Duration::from_secs(3), &mut replacement_task).await;
        if replacement_shutdown.is_err() {
            replacement_task.abort();
            let _ = replacement_task.await;
        }
        exercise
            .expect("owned sharing fixture timed out")
            .expect("owned sharing fixture panicked");
        shutdown.unwrap().unwrap().unwrap();
        replacement_shutdown.unwrap().unwrap().unwrap();
        assert_eq!(state.lock().unwrap().unexpected, 0);
    }

    #[tokio::test]
    async fn pending_sharing_never_publishes_and_cancel_recreate_rejects_old_capability() {
        use super::super::AvailableSet;
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let endpoint = root.join("endpoint.json");
        let account = "ab".repeat(32);
        let available = AvailableSet {
            can_write: None,
            id: "11".repeat(16),
            name: "Fixture documents".into(),
            account_id: account.clone(),
        };
        let set: SyncSet = serde_json::from_value(serde_json::json!({
            "id": available.id, "name": available.name, "local_root": root.join("documents"),
            "account_id": account, "group_ids": ["fixture-group"],
            "mode": "send_receive", "resource_creation_pending": false,
        }))
        .unwrap();
        let state = Arc::new(Mutex::new(FixtureState {
            account,
            group: snapshot(&available.account_id),
            resources: resources(&set),
            grants: vec![],
            reject_grant: false,
            allow_setup: true,
            app_registrations: 0,
            unexpected: 0,
        }));
        let mut engine = SyncEngine::open_with_endpoint(root.join("config"), endpoint).unwrap();
        let server = centeral_sdk::Server::bind(
            engine.endpoint_path.as_ref().unwrap(),
            Fixture(state.clone()),
        )
        .await
        .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let mut server_task = tokio::spawn(server.run_until(async move {
            let _ = stopped.await;
        }));
        let task_state = state.clone();
        let mut task = tokio::spawn(async move {
            let error = engine
                .attach_set_for_account_with_mode(
                    &available,
                    "Fixture documents",
                    root.join("documents"),
                    vec!["fixture-group".into()],
                    SyncMode::SendReceive,
                )
                .await
                .unwrap_err();
            assert!(matches!(error, Error::SharingReviewRequired { .. }));
            let pending = engine.pending_creations().unwrap().pop().unwrap();
            assert!(pending.ready_for_sharing());
            assert!(
                engine.sets().is_empty(),
                "unreviewed requested group must stay hidden from legacy sync"
            );
            assert!(
                engine
                    .review_sharing(&pending.set, "fixture-group")
                    .await
                    .is_err()
            );
            assert!(
                engine
                    .review_group_sharing(&pending.set, "fixture-group")
                    .await
                    .is_err()
            );
            assert!(
                engine
                    .review_group_unsharing(&pending.set, "fixture-group")
                    .await
                    .is_err()
            );
            task_state.lock().unwrap().allow_setup = false;
            let before_config = std::fs::read(root.join("config/config.json")).unwrap();
            let before_stage =
                std::fs::read(root.join("config/state/pending-creations.json")).unwrap();
            let journal_path = root
                .join("config/state")
                .join(format!("{}.bundle.json", pending.set.id));
            let before_journal = std::fs::read(&journal_path).unwrap();
            let registrations = task_state.lock().unwrap().app_registrations;
            let review = engine
                .review_pending_sharing(&pending, "fixture-group")
                .await
                .unwrap();
            assert_eq!(review.pending_creation(), Some(&pending));
            assert_eq!(review.description().expected_set, pending.set);
            assert!(task_state.lock().unwrap().grants.is_empty());
            assert_eq!(task_state.lock().unwrap().app_registrations, registrations);
            assert_eq!(
                std::fs::read(root.join("config/config.json")).unwrap(),
                before_config
            );
            assert_eq!(
                std::fs::read(root.join("config/state/pending-creations.json")).unwrap(),
                before_stage
            );
            assert_eq!(std::fs::read(&journal_path).unwrap(), before_journal);

            let marker = root.join("documents/owned-fixture.txt");
            std::fs::write(&marker, b"Owned pending sharing fixture.\n").unwrap();
            engine.cancel_creation(&pending).await.unwrap();
            assert!(engine.pending_creations().unwrap().is_empty());
            assert!(engine.apply_sharing(&review).await.is_err());
            assert!(
                engine
                    .review_pending_sharing(&pending, "fixture-group")
                    .await
                    .is_err()
            );
            assert!(task_state.lock().unwrap().grants.is_empty());

            // Reuse the same account/resource/path/inode and request. Only the
            // persisted setup identity distinguishes this new explicit setup.
            task_state.lock().unwrap().allow_setup = true;
            let error = engine
                .attach_set_for_account_with_mode(
                    &available,
                    "Fixture documents",
                    root.join("documents"),
                    vec!["fixture-group".into()],
                    SyncMode::SendReceive,
                )
                .await
                .unwrap_err();
            assert!(matches!(error, Error::SharingReviewRequired { .. }));
            task_state.lock().unwrap().allow_setup = false;
            let replacement = engine.pending_creations().unwrap().pop().unwrap();
            assert_eq!(replacement.set, pending.set);
            assert_ne!(
                replacement, pending,
                "new setup needs a fresh opaque identity"
            );
            assert!(engine.apply_sharing(&review).await.is_err());
            assert!(task_state.lock().unwrap().grants.is_empty());
            let fresh = engine
                .review_pending_sharing(&replacement, "fixture-group")
                .await
                .unwrap();
            assert_eq!(fresh.pending_creation(), Some(&replacement));
            assert!(engine.sets().is_empty());
            let replacement_stage =
                std::fs::read(root.join("config/state/pending-creations.json")).unwrap();
            let replacement_journal = std::fs::read(&journal_path).unwrap();
            engine.apply_sharing(&fresh).await.unwrap();
            assert_eq!(task_state.lock().unwrap().grants.len(), 1);
            assert!(
                engine.sets().is_empty(),
                "grant must not Retry or publish setup automatically"
            );
            assert_eq!(
                engine.pending_creations().unwrap(),
                vec![replacement.clone()]
            );
            assert_eq!(
                std::fs::read(root.join("config/config.json")).unwrap(),
                before_config
            );
            assert_eq!(
                std::fs::read(root.join("config/state/pending-creations.json")).unwrap(),
                replacement_stage
            );
            assert_eq!(std::fs::read(&journal_path).unwrap(), replacement_journal);
            assert_eq!(
                std::fs::read(&marker).unwrap(),
                b"Owned pending sharing fixture.\n"
            );
            engine.cancel_creation(&replacement).await.unwrap();
            assert!(engine.pending_creations().unwrap().is_empty());
        });
        let exercise = tokio::time::timeout(std::time::Duration::from_secs(30), &mut task).await;
        if exercise.is_err() {
            task.abort();
            let _ = task.await;
        }
        let _ = stop.send(());
        let shutdown =
            tokio::time::timeout(std::time::Duration::from_secs(3), &mut server_task).await;
        if shutdown.is_err() {
            server_task.abort();
            let _ = server_task.await;
        }
        exercise
            .expect("owned pending sharing fixture timed out")
            .expect("owned pending sharing fixture panicked");
        shutdown.unwrap().unwrap().unwrap();
        assert_eq!(state.lock().unwrap().unexpected, 0);
    }
}
