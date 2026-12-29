//! Local original-export policy, never resource metadata or peer-supplied authority.
use super::folder_read::ApprovedExport;
use super::*;
use centeral_sdk::live_folder_policy::*;
use sha2::{Digest, Sha256};

pub(super) const MAX_POLICIES: usize = 128;
pub(super) type Policies = BTreeMap<String, StoredPolicy>;
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StoredPolicy {
    scope: FolderPolicyScope,
    revision: u64,
    policy: FolderPolicy,
    retired: bool,
    #[serde(default)]
    durable_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reviewed_folder_instance: Option<String>,
}
pub(super) fn deserialize_policies<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Policies, D::Error> {
    struct BoundedPolicies;
    impl<'de> serde::de::Visitor<'de> for BoundedPolicies {
        type Value = Policies;
        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("bounded original folder policies")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Policies, A::Error> {
            let mut result = Policies::new();
            while let Some((key, record)) = map.next_entry::<String, StoredPolicy>()? {
                if result.len() >= MAX_POLICIES
                    || result.contains_key(&key)
                    || record.revision == 0
                    || record.scope.validate().is_err()
                    || record.policy.validate().is_err()
                    || record.durable_root.as_ref().is_some_and(|value| {
                        value.len() != 64
                            || !value
                                .bytes()
                                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                    })
                    || record.reviewed_folder_instance.as_ref().is_some_and(|value| {
                        record.durable_root.is_none() || value.len()!=32 ||
                            !value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                    })
                    || key != identity_scope(&record.scope, record.durable_root.as_deref())
                {
                    return Err(serde::de::Error::custom(
                        "invalid original folder policy storage",
                    ));
                }
                result.insert(key, record);
            }
            Ok(result)
        }
    }
    deserializer.deserialize_map(BoundedPolicies)
}
fn identity_scope(scope: &FolderPolicyScope, durable_root: Option<&str>) -> String {
    digest(
        &serde_json::to_vec(&(
            &scope.account,
            &scope.device,
            &scope.resource.app_id,
            &scope.resource,
            &scope.public_key,
            durable_root
                .map(|root| ("root", root))
                .unwrap_or(("export", scope.target.export_id.as_str())),
        ))
        .expect("string tuple serializes"),
    )
}
fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
/// Rebind the original authorization scope to its separately persisted physical
/// root. A new read-only Review has its own scope and cannot replace this record.
#[cfg(all(target_os = "linux", feature = "desktop"))]
pub(super) fn validate_retired_recovery_binding(
    state: &ServiceState,
    original_scope: &FolderPolicyScope,
    durable_root: &str,
) -> Result<(), String> {
    original_scope
        .validate()
        .map_err(|_| "Invalid saved recovery policy scope")?;
    if durable_root.len() != 64
        || !durable_root
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err("Invalid saved recovery physical root".into());
    }
    let mut matches = state
        .folder_policies
        .iter()
        .filter(|(_, row)| row.scope == *original_scope);
    let (key, row) = matches
        .next()
        .ok_or("Original recovery policy binding unavailable")?;
    if matches.next().is_some()
        || !row.retired
        || row.revision == 0
        || row.durable_root.as_deref() != Some(durable_root)
        || row.policy.validate().is_err()
        || *key != identity_scope(original_scope, Some(durable_root))
    {
        return Err("Original recovery policy binding changed".into());
    }
    Ok(())
}
#[cfg(test)]
fn identity(export: &ApprovedExport) -> String {
    identity_scope(&scope("", export), None)
}
fn family(row: &StoredPolicy, export: &ApprovedExport) -> bool {
    row.scope.account == export.account
        && row.scope.device == export.device
        && row.scope.resource == export.resource
        && row.scope.public_key == export.public_key
}
fn latest<'a>(state: &'a ServiceState, export: &ApprovedExport) -> Option<&'a StoredPolicy> {
    state
        .folder_policies
        .values()
        .filter(|row| family(row, export) && row.scope.target.export_id == export.id)
        .max_by_key(|row| (row.scope.target.export_revision, row.revision))
}
fn current<'a>(
    state: &'a ServiceState,
    instance: &str,
    export: &ApprovedExport,
) -> Option<&'a StoredPolicy> {
    let expected = scope(instance, export);
    state
        .folder_policies
        .values()
        .find(|row| row.scope == expected)
}
pub(super) fn scope(instance: &str, export: &ApprovedExport) -> FolderPolicyScope {
    FolderPolicyScope {
        target: FolderPolicyTarget {
            provider_instance: instance.into(),
            export_id: export.id.clone(),
            export_revision: export.revision,
        },
        account: export.account.clone(),
        device: export.device.clone(),
        resource: export.resource.clone(),
        public_key: export.public_key.clone(),
        root_binding: digest(export.root_identity.as_bytes()),
    }
}
pub(super) fn revision(state: &ServiceState, export: &ApprovedExport) -> u64 {
    latest(state, export).map_or(0, |row| row.revision)
}

fn resource_rights(state: &ServiceState, export: &ApprovedExport, account: &str) -> FolderRights {
    if account == export.account {
        return FolderRights {
            read: true,
            write: true,
        };
    }
    if !state
        .people
        .iter()
        .any(|row| row.public_key == account && row.status == ConnectionStatus::Connected)
    {
        return FolderRights::default();
    }
    let mut rights = FolderRights::default();
    for group in &state.groups {
        if !group.resources.contains(&export.resource)
            || unique_group_member_index(group, &export.account)
                .ok()
                .flatten()
                .is_none()
        {
            continue;
        }
        if let Some(index) = unique_group_member_index(group, account).ok().flatten() {
            rights.read = true;
            rights.write |= group.members[index].role.can_write();
        }
    }
    rights
}
fn matches_principal(
    state: &ServiceState,
    export: &ApprovedExport,
    principal: &FolderPrincipal,
    account: &str,
) -> bool {
    match principal {
        FolderPrincipal::Account { account: wanted } => account == wanted,
        FolderPrincipal::Group { group_id } => state.groups.iter().any(|group| {
            group.id == *group_id
                && group.resources.contains(&export.resource)
                && unique_group_member_index(group, &export.account)
                    .ok()
                    .flatten()
                    .is_some()
                && unique_group_member_index(group, account)
                    .ok()
                    .flatten()
                    .is_some()
        }),
    }
}
fn effective(
    state: &ServiceState,
    export: &ApprovedExport,
    policy: Option<&FolderPolicy>,
    account: &str,
    available: bool,
) -> FolderEffectiveRights {
    let resource_rights = resource_rights(state, export, account);
    let sources: Vec<_> = policy.map_or_else(Vec::new, |policy| {
        policy
            .grants
            .iter()
            .filter(|grant| matches_principal(state, export, &grant.principal, account))
            .cloned()
            .collect()
    });
    let requested = policy.map_or(
        FolderRights {
            read: true,
            write: false,
        },
        |policy| FolderRights {
            read: policy.ceiling.read && sources.iter().any(|grant| grant.rights.read),
            write: policy.ceiling.write && sources.iter().any(|grant| grant.rights.write),
        },
    );
    FolderEffectiveRights {
        account: account.into(),
        resource_rights,
        sources,
        requested,
        effective: FolderRights {
            read: available && requested.read && resource_rights.read,
            write: false,
        },
    }
}
fn mode(state: &ServiceState, instance: &str, export: &ApprovedExport) -> FolderPolicyMode {
    match current(state, instance, export) {
        Some(row) if row.retired => FolderPolicyMode::Retired,
        Some(row) if row.revision > 0 && row.policy.validate().is_ok() => {
            FolderPolicyMode::Explicit
        }
        _ if state
            .folder_policies
            .values()
            .any(|row| family(row, export)) =>
        {
            FolderPolicyMode::LifecycleChanged
        }
        _ => FolderPolicyMode::LegacyReadOnly,
    }
}
/// Wake readiness requires the exact current own-account explicit READ and platform root.
#[cfg(all(feature="mesh-core",any(target_os="linux",target_os="android")))]
pub(super) fn read_wake_own_read(state:&ServiceState,instance:&str,export:&ApprovedExport,durable_root:&str)->bool{
    let expected=scope(instance,export);
    let mut rows=state.folder_policies.iter().filter(|(_,row)|row.scope==expected);
    let Some((key,row))=rows.next()else{return false};
    let read=FolderRights{read:true,write:false};
    rows.next().is_none()&&!row.retired&&row.revision>0&&row.policy.validate().is_ok()&&
        row.durable_root.as_deref()==Some(durable_root)&&*key==identity_scope(&row.scope,Some(durable_root))&&
        row.policy.ceiling==read&&matches!(row.policy.grants.as_slice(),
            [FolderGrant{principal:FolderPrincipal::Account{account},rights}] if account==&export.account&&*rights==read)&&
        !state.groups.iter().any(|group|group.resources.contains(&export.resource))&&
        allows_read(state,instance,export,&export.account)
}
/// Cold proof is cleanup-only and binds the exact previous Provider scope,
/// one unique original durable policy and physical root, never a new grant.
#[cfg(all(feature="mesh-core",any(target_os="android",all(test,target_os="linux"))))]
pub(super) fn cold_read_policy(state:&ServiceState,current_instance:&str,current_folder_instance:&str,old_instance:&str,export:&ApprovedExport,root:&str)->Result<(String,bool),String>{
    if old_instance.len()!=32||old_instance==current_folder_instance||root.len()!=64{return Err("Original cold READ epoch invalid".into())}
    let mut rows=state.folder_policies.iter().filter(|(_,row)|family(row,export)&&row.scope.target.export_id==export.id&&row.scope.target.export_revision==export.revision);
    let (key,row)=rows.next().ok_or("Original cold READ policy unavailable")?;
    let read=FolderRights{read:true,write:false};
    if rows.next().is_some()||row.reviewed_folder_instance.as_deref()!=Some(old_instance)||
        row.scope.target.provider_instance==current_instance||
        row.scope!=scope(&row.scope.target.provider_instance,export)||row.revision==0||row.policy.validate().is_err()||
        row.durable_root.as_deref()!=Some(root)||*key!=identity_scope(&row.scope,Some(root))||row.policy.ceiling!=read||
        !matches!(row.policy.grants.as_slice(),[FolderGrant{principal:FolderPrincipal::Account{account},rights}] if account==&export.account&&*rights==read)||
        state.groups.iter().any(|g|g.resources.contains(&export.resource)){return Err("Original cold READ policy changed".into())}
    Ok((key.clone(),!row.retired))
}
#[cfg(all(feature="mesh-core",any(target_os="android",all(test,target_os="linux"))))]
pub(super) fn retire_cold_read_policy(s:&CenteralService,state:&mut ServiceState,old_instance:&str,export:&ApprovedExport,root:&str)->Result<(),String>{
    let (key,active)=cold_read_policy(state,&s.persistent_forward_instance,&s.folder_reads.instance,old_instance,export,root)?;
    if !active{return Ok(())}
    let previous=state.folder_policies.get(&key).cloned().ok_or("Original cold policy missing")?;
    let mut next=previous.clone();next.retired=true;next.revision=next.revision.checked_add(1).ok_or("Policy revision exhausted")?;
    state.folder_policies.insert(key.clone(),next);
    if let Err(error)=s.persist(state){state.folder_policies.insert(key,previous);return Err(error)}
    Ok(())
}
pub(super) fn allows_read(
    state: &ServiceState,
    instance: &str,
    export: &ApprovedExport,
    account: &str,
) -> bool {
    let available = matches!(
        mode(state, instance, export),
        FolderPolicyMode::LegacyReadOnly | FolderPolicyMode::Explicit
    );
    let policy = current(state, instance, export)
        .or_else(|| latest(state, export))
        .map(|row| &row.policy);
    effective(state, export, policy, account, available)
        .effective
        .read
}

fn audience(
    state: &ServiceState,
    export: &ApprovedExport,
    policy: Option<&FolderPolicy>,
    available: bool,
) -> Result<Vec<FolderEffectiveRights>, String> {
    let mut accounts = BTreeSet::from([export.account.clone()]);
    for group in &state.groups {
        if group.resources.contains(&export.resource)
            && unique_group_member_index(group, &export.account)
                .ok()
                .flatten()
                .is_some()
        {
            accounts.extend(group.members.iter().map(|row| row.public_key.clone()));
        }
    }
    if accounts.len() > MAX_AUDIENCE
        || super::folder_read_audience::capture(state, export)
            .groups
            .len()
            > MAX_AUDIENCE
    {
        return Err("Folder audience exceeds review capacity".into());
    }
    Ok(accounts
        .into_iter()
        .map(|account| effective(state, export, policy, &account, available))
        .collect())
}

/// Requested Write is only eligibility for the separately approved new-file
/// protocol. Read-v1 projections deliberately retain their existing schema.
pub(super) fn upload_rights_allow(rights: &FolderEffectiveRights) -> bool {
    rights.effective.read && rights.requested.write && rights.resource_rights.write
}
pub(super) fn allows_upload(
    state: &ServiceState,
    instance: &str,
    export: &ApprovedExport,
    account: &str,
) -> bool {
    let Some(row) = current(state, instance, export).filter(|row| !row.retired) else {
        return false;
    };
    let rights = effective(state, export, Some(&row.policy), account, true);
    mode(state, instance, export) == FolderPolicyMode::Explicit && upload_rights_allow(&rights)
}
#[cfg(any(all(target_os = "linux", feature = "desktop"), target_os = "android", test))]
pub(super) fn matches_upload_policy(
    state: &ServiceState,
    instance: &str,
    export: &ApprovedExport,
    policy: &FolderPolicy,
) -> bool {
    current(state, instance, export)
        .is_some_and(|row| !row.retired && row.policy == *policy && policy.ceiling.write)
}
fn fingerprint(state: &ServiceState, export: &ApprovedExport) -> Result<String, String> {
    let audience = super::folder_read_audience::capture(state, export);
    let revisions: BTreeMap<_, _> = audience
        .groups
        .iter()
        .map(|group| (&group.id, state.group_revisions.get(&group.id)))
        .collect();
    serde_json::to_vec(&(&audience, revisions))
        .map(|bytes| digest(&bytes))
        .map_err(|_| "Folder audience unavailable".into())
}
fn validate_principals(
    state: &ServiceState,
    export: &ApprovedExport,
    policy: &FolderPolicy,
) -> Result<(), String> {
    policy.validate().map_err(|_| "Invalid folder policy")?;
    for grant in &policy.grants {
        let known = match &grant.principal {
            FolderPrincipal::Account { account } => {
                account == &export.account
                    || state.groups.iter().any(|group| {
                        group.resources.contains(&export.resource)
                            && unique_group_member_index(group, &export.account)
                                .ok()
                                .flatten()
                                .is_some()
                            && unique_group_member_index(group, account)
                                .ok()
                                .flatten()
                                .is_some()
                    })
            }
            FolderPrincipal::Group { group_id } => state.groups.iter().any(|group| {
                group.id == *group_id
                    && group.resources.contains(&export.resource)
                    && unique_group_member_index(group, &export.account)
                        .ok()
                        .flatten()
                        .is_some()
            }),
        };
        if !known {
            return Err("Folder policy principal is outside current resource sharing".into());
        }
    }
    Ok(())
}
fn projected(
    state: &ServiceState,
    instance: &str,
    export: &ApprovedExport,
) -> Result<FolderPolicyState, String> {
    let mode = mode(state, instance, export);
    let policy = current(state, instance, export).map(|row| row.policy.clone());
    let available = matches!(
        mode,
        FolderPolicyMode::LegacyReadOnly | FolderPolicyMode::Explicit
    );
    Ok(FolderPolicyState {
        scope: scope(instance, export),
        revision: revision(state, export),
        mode,
        audience: audience(state, export, policy.as_ref(), available)?,
        policy,
        write_supported: false,
        accounts: super::folder_read_audience::capture(state, export).accounts,
        groups: super::folder_read_audience::capture(state, export).groups,
    })
}
fn failure(error: &str) -> Response {
    let (code, message) = match error {
        "Folder policy capacity reached" => (
            "folder_policy_capacity",
            "Policy storage is full; retained lifecycle records were preserved",
        ),
        "Folder policy revision exhausted" => (
            "folder_policy_revision_exhausted",
            "The original policy revision cannot advance",
        ),
        "Folder policy review changed" => (
            "folder_policy_review_changed",
            "Review current folder permissions again",
        ),
        "Folder policy epoch retired" => (
            "folder_policy_epoch_retired",
            "The original folder epoch has retired",
        ),
        "Folder policy persistence failed" => (
            "folder_policy_persistence_failed",
            "Policy persistence failed; query the original policy before retrying",
        ),
        "Folder audience exceeds review capacity" => (
            "folder_policy_review_capacity",
            "The complete audience exceeds the policy review bound",
        ),
        _ => (
            "folder_policy_unavailable",
            "Original folder approval, owner or policy is unavailable",
        ),
    };
    Response::Error {
        code: code.into(),
        message: message.into(),
    }
}

/// Prospective rights require an actual adapter-owned proof. A matching saved
/// config may survive Stop/restart, but no root or session is approved here.
pub(super) fn prospective(
    state: &ServiceState,
    instance: &str,
    export: &ApprovedExport,
    durable_root: Option<&str>,
    intent: Option<&FolderPolicyUpdate>,
) -> Result<FolderPolicyState, String> {
    let expected = scope(instance, export);
    let same_root = durable_root.and_then(|root| {
        state
            .folder_policies
            .get(&identity_scope(&expected, Some(root)))
    });
    let exact = current(state, instance, export);
    let stored = same_root.or(exact).or_else(|| latest(state, export));
    let revision = stored
        .map_or(0, |row| row.revision)
        .max(revision(state, export));
    let recognized = same_root.is_some() || exact.is_some_and(|row| !row.retired);
    let mode = if intent.is_some() || recognized {
        FolderPolicyMode::Explicit
    } else if state
        .folder_policies
        .values()
        .any(|row| family(row, export))
    {
        FolderPolicyMode::LifecycleChanged
    } else {
        FolderPolicyMode::LegacyReadOnly
    };
    let policy = intent
        .map(|value| value.policy.clone())
        .or_else(|| stored.filter(|_| recognized).map(|row| row.policy.clone()));
    let available = matches!(
        mode,
        FolderPolicyMode::Explicit | FolderPolicyMode::LegacyReadOnly
    );
    if let Some(intent) = intent {
        intent.validate().map_err(|_| "Invalid folder policy")?;
        if intent.scope != expected
            || intent.expected_revision != revision
            || intent.audience_fingerprint != fingerprint(state, export)?
        {
            return Err("Folder policy review changed".into());
        }
        validate_principals(state, export, &intent.policy)?;
    }
    let revision = if intent.is_some() || same_root.is_some() {
        revision
            .checked_add(1)
            .ok_or("Folder policy revision exhausted")?
    } else {
        revision
    };
    Ok(FolderPolicyState {
        scope: expected,
        revision,
        mode,
        audience: audience(state, export, policy.as_ref(), available)?,
        policy,
        write_supported: false,
        accounts: super::folder_read_audience::capture(state, export).accounts,
        groups: super::folder_read_audience::capture(state, export).groups,
    })
}
pub(super) fn preview_owned(
    state: &ServiceState,
    instance: &str,
    export: &ApprovedExport,
    durable_root: Option<&str>,
    policy: FolderPolicy,
) -> Result<FolderPolicyPreview, String> {
    validate_principals(state, export, &policy)?;
    let before = prospective(state, instance, export, durable_root, None)?;
    let stored_revision = durable_root
        .and_then(|root| {
            state
                .folder_policies
                .get(&identity_scope(&before.scope, Some(root)))
        })
        .map_or(0, |row| row.revision)
        .max(revision(state, export));
    let update = FolderPolicyUpdate {
        scope: before.scope,
        expected_revision: stored_revision,
        audience_fingerprint: fingerprint(state, export)?,
        policy,
    };
    let after = prospective(state, instance, export, durable_root, Some(&update))?;
    Ok(FolderPolicyPreview {
        update,
        audience: after.audience,
        accounts: after.accounts,
        groups: after.groups,
        write_supported: false,
    })
}

impl CenteralService {
    /// Called only inside the real reviewed approval transaction, before any
    /// hosted session or advertisement can become available. Registry and state
    /// ownership validate the root; this DTO alone cannot call this seam.
    pub(super) fn commit_folder_policy_approval(
        &self,
        state: &mut ServiceState,
        export: &ApprovedExport,
        durable_root: Option<&str>,
        intent: Option<&FolderPolicyUpdate>,
    ) -> Result<(), String> {
        let preview = prospective(
            state,
            &self.persistent_forward_instance,
            export,
            durable_root,
            intent,
        )?;
        let key = identity_scope(&preview.scope, durable_root);
        let existing = state.folder_policies.get(&key).cloned();
        let Some(policy) = intent.map(|value| value.policy.clone()).or_else(|| {
            durable_root
                .and(existing.as_ref())
                .map(|row| row.policy.clone())
        }) else {
            return Ok(());
        };
        if intent.is_none()
            && existing
                .as_ref()
                .is_some_and(|row| row.scope == preview.scope && !row.retired)
        {
            return Ok(());
        }
        if existing.is_none() && state.folder_policies.len() >= MAX_POLICIES {
            return Err("Folder policy capacity reached".into());
        }
        let revision = preview.revision;
        state.folder_policies.insert(
            key.clone(),
            StoredPolicy {
                scope: preview.scope,
                revision,
                policy,
                retired: false,
                durable_root: durable_root.map(str::to_owned),
                reviewed_folder_instance: if cfg!(feature="reviewed-read-wake"){durable_root.map(|_|self.folder_reads.instance.clone())}else{None},
            },
        );
        if self.persist(state).is_err() {
            if let Some(previous) = existing {
                state.folder_policies.insert(key, previous);
            } else {
                state.folder_policies.remove(&key);
            }
            return Err("Folder policy persistence failed".into());
        }
        Ok(())
    }
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(super) fn folder_policy_projection(
        &self,
        state: &ServiceState,
        export: &ApprovedExport,
    ) -> Result<FolderPolicyState, String> {
        let mut result = projected(state, &self.persistent_forward_instance, export)?;
        if self
            .folder_reads
            .with_active_admission(|| self.validate_folder_publication(state, export, true))
            .is_err()
        {
            result.mode = FolderPolicyMode::LifecycleChanged;
            for row in &mut result.audience {
                row.effective = FolderRights::default();
            }
        }
        Ok(result)
    }

    pub(super) async fn get_folder_policy(
        &self,
        app: &str,
        target: FolderPolicyTarget,
    ) -> Response {
        let state = self.state.lock().await;
        let result = self.folder_reads.with_active_admission(|| {
            let export = self.folder_policy_export(&state, app, &target)?;
            projected(&state, &self.persistent_forward_instance, &export)
        });
        match result {
            Ok(value) => Response::FolderPolicy(value),
            Err(error) => failure(&error),
        }
    }
    pub(super) async fn preview_folder_policy(
        &self,
        app: &str,
        request: FolderPolicyPreviewRequest,
    ) -> Response {
        let state = self.state.lock().await;
        let result = self.folder_reads.with_active_admission(|| {
            request.validate().map_err(|_| "Invalid folder policy")?;
            let export = self.folder_policy_export(&state, app, &request.target)?;
            validate_principals(&state, &export, &request.policy)?;
            Ok(FolderPolicyPreview {
                update: FolderPolicyUpdate {
                    scope: scope(&self.persistent_forward_instance, &export),
                    expected_revision: revision(&state, &export),
                    audience_fingerprint: fingerprint(&state, &export)?,
                    policy: request.policy.clone(),
                },
                audience: audience(&state, &export, Some(&request.policy), true)?,
                accounts: super::folder_read_audience::capture(&state, &export).accounts,
                groups: super::folder_read_audience::capture(&state, &export).groups,
                write_supported: false,
            })
        });
        match result {
            Ok(value) => Response::FolderPolicyPreview(value),
            Err(error) => failure(&error),
        }
    }
    pub(super) async fn update_folder_policy(
        &self,
        app: &str,
        update: FolderPolicyUpdate,
    ) -> Response {
        self.update_folder_policy_with_stop(app, update, None).await
    }
    pub(super) async fn update_folder_policy_with_stop(
        &self,
        app: &str,
        update: FolderPolicyUpdate,
        stop: Option<&watch::Sender<bool>>,
    ) -> Response {
        let mut state = self.state.lock().await;
        let result = self.folder_reads.with_active_admission(|| {
            // The held read serializes the final mutation against the original
            // platform lease's synchronous Stop, with no await or nested borrow.
            let stopped = stop.map(watch::Sender::borrow);
            if stopped.as_ref().is_some_and(|value| **value) {
                return Err("Original folder lease stopped".into());
            }
            update.validate().map_err(|_| "Invalid folder policy")?;
            let export = self.folder_policy_export(&state, app, &update.scope.target)?;
            let durable_root = self.folder_policy_root(&export)?;
            if update.scope != scope(&self.persistent_forward_instance, &export)
                || update.expected_revision != revision(&state, &export)
                || update.audience_fingerprint != fingerprint(&state, &export)?
            {
                return Err("Folder policy review changed".into());
            }
            validate_principals(&state, &export, &update.policy)?;
            audience(&state, &export, Some(&update.policy), true)?;
            let key = identity_scope(&update.scope, durable_root.as_deref());
            if let Some(previous) = state.folder_policies.get(&key) {
                if (previous.retired || previous.scope != update.scope)
                    && export.revision <= previous.scope.target.export_revision
                {
                    return Err("Folder policy epoch retired".into());
                }
            } else if state.folder_policies.len() >= MAX_POLICIES {
                return Err("Folder policy capacity reached".into());
            }
            let revision = update
                .expected_revision
                .checked_add(1)
                .ok_or("Folder policy revision exhausted")?;
            let reviewed_folder_instance=state.folder_policies.get(&key)
                .and_then(|row|row.reviewed_folder_instance.clone());
            let previous = state.folder_policies.insert(
                key.clone(),
                StoredPolicy {
                    scope: update.scope,
                    revision,
                    policy: update.policy,
                    retired: false,
                    durable_root,
                    reviewed_folder_instance,
                },
            );
            if self.persist(&state).is_err() {
                if let Some(previous) = previous {
                    state.folder_policies.insert(key, previous);
                } else {
                    state.folder_policies.remove(&key);
                }
                return Err("Folder policy persistence failed".into());
            }
            projected(&state, &self.persistent_forward_instance, &export)
        });
        match result {
            Ok(value) => Response::FolderPolicy(value),
            Err(error) => failure(&error),
        }
    }
    /// Stop closes capability admission even if persisting its tombstone fails.
    /// Retrying persists the same original epoch, never another root's policy.
    pub(super) fn retire_folder_policy(
        &self,
        state: &mut ServiceState,
        export: &ApprovedExport,
    ) -> Result<(), String> {
        let expected = scope(&self.persistent_forward_instance, export);
        let Some((key, previous)) = state
            .folder_policies
            .iter()
            .find(|(_, row)| row.scope == expected)
            .map(|(key, row)| (key.clone(), row.clone()))
        else {
            return Ok(());
        };
        if previous.scope != scope(&self.persistent_forward_instance, export) || previous.retired {
            return Ok(());
        }
        let mut next = previous.clone();
        next.retired = true;
        next.revision = next
            .revision
            .checked_add(1)
            .ok_or("Folder policy revision exhausted")?;
        state.folder_policies.insert(key.clone(), next);
        if let Err(error) = self.persist(state) {
            state.folder_policies.insert(key, previous);
            return Err(error);
        }
        Ok(())
    }
    pub(super) async fn retire_runtime_folder_policies(&self) -> Result<(), String> {
        let mut state = self.state.lock().await;
        let previous = state.folder_policies.clone();
        let mut changed = false;
        if state.folder_policies.values().any(|row| {
            row.scope.target.provider_instance == self.persistent_forward_instance
                && !row.retired
                && row.revision == u64::MAX
        }) {
            return Err("Folder policy revision exhausted".into());
        }
        for row in state.folder_policies.values_mut().filter(|row| {
            row.scope.target.provider_instance == self.persistent_forward_instance && !row.retired
        }) {
            row.revision += 1;
            row.retired = true;
            changed = true;
        }
        if changed && let Err(error) = self.persist(&state) {
            state.folder_policies = previous;
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(test)]
pub(super) async fn verify_policy_storage(
    service: &CenteralService,
    export: &ApprovedExport,
    remote: &str,
) -> Result<(), String> {
    // Read the actual encrypted/plain owned fixture persistence; changing the
    // instance argument below models the restart gate, not a restarted runtime.
    let saved = load_state(&service.base_path, service.state_key.as_ref())?;
    let instance = &service.persistent_forward_instance;
    if !allows_read(&saved, instance, export, remote)
        || allows_read(&saved, "different-original-provider", export, remote)
    {
        return Err("Persisted policy lost its original Provider binding".into());
    }
    let mut changed = export.clone();
    changed.root_identity.push_str("-different");
    if allows_read(&saved, instance, &changed, remote) {
        return Err("Different root inherited stored Read".into());
    }
    let mut new_identity = export.clone();
    new_identity.public_key = "0".repeat(64);
    if mode(&saved, instance, &new_identity) != FolderPolicyMode::LegacyReadOnly {
        return Err("Different resource public key inherited old policy".into());
    }
    // No policy in old serialized states stays absent, not an explicit allow.
    let empty =
        serde_json::to_value(ServiceState::default()).map_err(|_| "Fixture serialization")?;
    if empty.get("folder_policies").is_some() {
        return Err("Legacy state bytes gained an empty policy map".into());
    }
    let decoded: ServiceState =
        serde_json::from_value(empty).map_err(|_| "Legacy fixture decode")?;
    if !decoded.folder_policies.is_empty() {
        return Err("Legacy state invented policy".into());
    }

    let policy = saved
        .folder_policies
        .get(&identity(export))
        .ok_or("Fixture policy missing")?
        .policy
        .clone();
    let mut probe = export.clone();
    probe.id = "policy-capacity-probe".into();
    probe.root_identity = "separate-capacity-review".into();
    service.approve_folder_export(probe.clone()).await?;
    let review = match service
        .preview_folder_policy(
            &export.app,
            FolderPolicyPreviewRequest {
                target: scope(instance, &probe).target,
                policy: policy.clone(),
            },
        )
        .await
    {
        Response::FolderPolicyPreview(value) => value,
        _ => return Err("Capacity fixture preview failed".into()),
    };
    let original = {
        let mut state = service.state.lock().await;
        let original = state.folder_policies.clone();
        let mut number = 0;
        while state.folder_policies.len() < MAX_POLICIES {
            let mut retired = export.clone();
            retired.id = format!("retired-capacity-{number}");
            number += 1;
            state.folder_policies.insert(
                identity(&retired),
                StoredPolicy {
                    scope: scope(instance, &retired),
                    revision: 2,
                    policy: policy.clone(),
                    retired: true,
                    durable_root: None,
                    reviewed_folder_instance: None,
                },
            );
        }
        original
    };
    let before = serde_json::to_vec(&service.state.lock().await.folder_policies)
        .map_err(|_| "Capacity fixture serialization")?;
    let rejected = service
        .update_folder_policy(&export.app, review.update)
        .await;
    let unchanged = {
        let mut state = service.state.lock().await;
        let unchanged = serde_json::to_vec(&state.folder_policies)
            .map_err(|_| "Capacity fixture serialization")?
            == before;
        state.folder_policies = original;
        unchanged
    };
    service
        .stop_folder_export(&export.app, &probe.id, probe.revision)
        .await?;
    if !matches!(rejected, Response::Error { .. }) || !unchanged {
        return Err("Full policy map evicted a retained tombstone".into());
    }

    let key = identity(export);
    let original = {
        let mut state = service.state.lock().await;
        let previous = state
            .folder_policies
            .get(&key)
            .ok_or("Original fixture policy")?
            .clone();
        state
            .folder_policies
            .get_mut(&key)
            .ok_or("Original fixture policy")?
            .revision = u64::MAX;
        previous
    };
    let update = {
        let state = service.state.lock().await;
        FolderPolicyUpdate {
            scope: scope(instance, export),
            expected_revision: u64::MAX,
            audience_fingerprint: fingerprint(&state, export)?,
            policy,
        }
    };
    let exhausted = service.update_folder_policy(&export.app, update).await;
    let mut state = service.state.lock().await;
    let no_wrap = state
        .folder_policies
        .get(&key)
        .is_some_and(|row| row.revision == u64::MAX);
    state.folder_policies.insert(key, original);
    if !matches!(exhausted, Response::Error { .. }) || !no_wrap {
        return Err("Policy revision wrapped".into());
    }
    Ok(())
}
