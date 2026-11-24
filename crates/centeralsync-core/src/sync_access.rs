//! Identity-bound preflight for the existing native three-resource sync bundle.
use super::sync_bundle_journal::BundleJournal;
use super::{
    Client, Error, Result, SyncMode, SyncSet, centeral_error, entries_resource, files_resource,
    is_hex, manifest_resource, validate_id,
};
use cap_std::fs::Dir;
use centeral_sdk::protocol::{ResourceAccessGrant, ResourceKind, ResourceRecord};
use std::collections::BTreeMap;

fn kinds(id: &str) -> [(String, ResourceKind); 3] {
    [
        (files_resource(id), ResourceKind::Hyperdrive),
        (manifest_resource(id), ResourceKind::KeyValue),
        (entries_resource(id), ResourceKind::AppendOnlyLog),
    ]
}

// Identify candidate bundles by key; the identity check still validates each member.
pub(super) fn bundle_member_id(resource_id: &str) -> Option<&str> {
    let (id, member) = resource_id.strip_prefix("sync/")?.split_once('/')?;
    (is_hex(id, 32) && matches!(member, "files" | "manifest" | "entries")).then_some(id)
}

pub(super) fn bundle_identities(
    app_id: &str,
    id: &str,
    resources: &[ResourceRecord],
) -> Result<BTreeMap<String, ResourceRecord>> {
    validate_id(id)?;
    let expected = kinds(id);
    let mut found = BTreeMap::new();
    for record in resources {
        if record.key.app_id != app_id {
            continue;
        }
        let Some((_, kind)) = expected
            .iter()
            .find(|(resource_id, _)| *resource_id == record.key.resource_id)
        else {
            continue;
        };
        if record.kind != *kind
            || record
                .metadata
                .get("centeralsync.set_id")
                .map(String::as_str)
                != Some(id)
            || !is_hex(&record.public_key, 64)
            || found
                .insert(record.key.resource_id.clone(), record.clone())
                .is_some()
        {
            return Err(Error::Centeral(
                "The sync resource bundle identity changed. Refresh its access before continuing."
                    .into(),
            ));
        }
    }
    Ok(found)
}

pub(super) async fn check_access(
    client: &Client,
    mode: SyncMode,
    bundle: &BTreeMap<String, ResourceRecord>,
) -> Result<()> {
    check_access_inner(client, mode, bundle, false).await
}

async fn check_access_inner(
    client: &Client,
    mode: SyncMode,
    bundle: &BTreeMap<String, ResourceRecord>,
    require_local_owner: bool,
) -> Result<()> {
    for record in bundle.values() {
        let access = client
            .resource_access(&record.key.resource_id, &record.public_key)
            .await
            .map_err(centeral_error)?;
        if access.key != record.key || access.public_key != record.public_key {
            return Err(Error::Centeral(
                "The sync resource identity changed. Refresh and retry.".into(),
            ));
        }
        if !access.can_read {
            return Err(Error::Centeral(
                "This sync space is no longer readable. Your local files are kept.".into(),
            ));
        }
        if mode.publishes() && !access.can_write {
            return Err(Error::Centeral("This sync space is read-only for this account. Choose Receive only to download updates; local changes are kept.".into()));
        }
        if require_local_owner
            && !access
                .grants
                .iter()
                .any(|grant| matches!(grant, ResourceAccessGrant::LocalOwner { .. }))
        {
            return Err(Error::Centeral("The new sync space is not owned by this account. Its creation intent is retained; no folder data was published.".into()));
        }
    }
    Ok(())
}

fn complete(id: &str, bundle: &BTreeMap<String, ResourceRecord>) -> bool {
    kinds(id)
        .iter()
        .all(|(resource, _)| bundle.contains_key(resource))
}

/// Observe one complete readable bundle using the caller's pinned list/client.
/// None omits incomplete or unreadable bundles; failures are not access guesses.
pub(super) async fn discover_bundle_write_access(
    client: &Client,
    id: &str,
    resources: &[ResourceRecord],
) -> Result<Option<bool>> {
    let bundle = bundle_identities(client.app_id(), id, resources)?;
    if !complete(id, &bundle) {
        return Ok(None);
    }
    let mut can_read = true;
    let mut can_write = true;
    for record in bundle.values() {
        let access = client
            .resource_access(&record.key.resource_id, &record.public_key)
            .await
            .map_err(centeral_error)?;
        if access.key != record.key || access.public_key != record.public_key {
            return Err(Error::Centeral(
                "The sync resource identity changed. Refresh and retry.".into(),
            ));
        }
        can_read &= access.can_read;
        can_write &= access.can_write;
    }
    Ok(can_read.then_some(can_write))
}

pub(super) async fn inspect_sync_bundle(
    client: &Client,
    set: &SyncSet,
    mode: SyncMode,
) -> Result<Vec<ResourceRecord>> {
    let resources = client.list_resources().await.map_err(centeral_error)?;
    let bundle = bundle_identities(client.app_id(), &set.id, &resources)?;
    if !complete(&set.id, &bundle) {
        return Err(missing_bundle());
    }
    check_access(client, mode, &bundle).await?;
    Ok(kinds(&set.id)
        .iter()
        .map(|(id, _)| bundle[id].clone())
        .collect())
}

fn missing_bundle() -> Error {
    Error::Centeral("This sync space's resource bundle is unavailable. Restore access to its known resources before retrying. If this was a new space that never finished creation, remove this folder's local configuration, then choose Create new sync space and select the retained folder. Removing the configuration keeps your files. Retry alone cannot create missing legacy resources.".into())
}

pub(super) async fn ensure_sync_bundle(
    client: &Client,
    set: &SyncSet,
    state: &Dir,
) -> Result<Vec<ResourceRecord>> {
    // The immutable intent is durable before the first registration. Its known
    // keys survive completed creation and every later mode change.
    let mut journal = BundleJournal::open_for(state, set, client.app_id())?;
    let resources = client.list_resources().await.map_err(centeral_error)?;
    let mut bundle = bundle_identities(client.app_id(), &set.id, &resources)?;
    journal.validate_known(&bundle)?;
    check_access_inner(client, set.mode, &bundle, journal.requires_initial_owner()).await?;
    if !complete(&set.id, &bundle) {
        if !set.mode.publishes() || !set.resource_creation_pending {
            return Err(missing_bundle());
        }
        // A lost first registration reply may be initially bound from a current
        // exact-intent, locally-owned observation. This is not proof that the
        // original reply was received. Once observed, that public key is fixed.
        for record in bundle.values() {
            journal.record(state, record)?;
        }
        for (id, kind) in kinds(&set.id) {
            if let std::collections::btree_map::Entry::Vacant(entry) = bundle.entry(id.clone()) {
                let metadata = journal
                    .creation_metadata()
                    .ok_or_else(missing_bundle)?
                    .clone();
                let registered = client
                    .register_resource(
                        &id,
                        format!(
                            "{} {}",
                            set.name,
                            id.rsplit('/').next().unwrap_or("resource")
                        ),
                        kind,
                        metadata,
                    )
                    .await
                    .map_err(centeral_error)?;
                let returned =
                    bundle_identities(client.app_id(), &set.id, std::slice::from_ref(&registered))?;
                if returned.len() != 1 || !returned.contains_key(&id) {
                    return Err(missing_bundle());
                }
                // Capture the actual registration reply before another RPC;
                // final listing cannot silently substitute a replacement key.
                journal.record(state, &registered)?;
                check_access_inner(client, set.mode, &returned, true).await?;
                entry.insert(registered);
            }
        }
        let resources = client.list_resources().await.map_err(centeral_error)?;
        bundle = bundle_identities(client.app_id(), &set.id, &resources)?;
        journal.validate_known(&bundle)?;
        if !complete(&set.id, &bundle) {
            return Err(missing_bundle());
        }
        check_access_inner(client, set.mode, &bundle, journal.requires_initial_owner()).await?;
    }
    journal.record_bundle(state, &bundle)?;
    Ok(kinds(&set.id)
        .iter()
        .map(|(id, _)| bundle[id].clone())
        .collect())
}

/// Configured groups are persisted user intent, not authority to create grants
/// in a background sync. The explicit sharing-review API owns grant mutations.
pub(super) async fn require_configured_group_shares(
    client: &Client,
    set: &SyncSet,
    bundle: &[ResourceRecord],
) -> Result<()> {
    let identities = bundle_identities(client.app_id(), &set.id, bundle)?;
    if !complete(&set.id, &identities) {
        return Err(missing_bundle());
    }
    if set.group_ids.is_empty() {
        return Ok(());
    }
    let groups = client.groups().await.map_err(centeral_error)?;
    for group_id in &set.group_ids {
        let matching = groups
            .iter()
            .filter(|group| group.id == *group_id)
            .collect::<Vec<_>>();
        if matching.len() != 1
            || !identities
                .values()
                .all(|record| matching[0].resources.contains(&record.key))
        {
            return Err(Error::SharingReviewRequired {
                group_id: group_id.clone(),
            });
        }
    }
    Ok(())
}
