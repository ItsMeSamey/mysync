//! Separately ordered routing hints. Resource records and their revision hashes
//! remain unchanged; these descriptors never confer root or filesystem authority.
use super::folder_read::ApprovedExport;
use super::*;
use centeral_sdk::live_folder::{PROTOCOL, ROOT_HANDLE};
use centeral_sdk::live_folder_catalog::{ExportDescriptor, ExportState, FolderCatalogEntry};
use centeral_sdk::live_folder_upload::{FolderUploadOffer, UploadApproval, UploadProfile};

type Result<T> = std::result::Result<T, String>;
pub(super) type Hosts = BTreeMap<String, ExportDescriptor>;
pub(super) type AdvertisementsMap = BTreeMap<String, Hosts>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UploadAdvertisement {
    descriptor: ExportDescriptor,
    profile: UploadProfile,
}
pub(super) type UploadHosts = BTreeMap<String, UploadAdvertisement>;
pub(super) type UploadOffersMap = BTreeMap<String, UploadHosts>;
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UploadAlternate {
    descriptor: ExportDescriptor,
    base_profile: UploadProfile,
    alternate_profile: UploadProfile,
}
pub(super) type AlternateHosts = BTreeMap<String, UploadAlternate>;
pub(super) type UploadAlternatesMap = BTreeMap<String, AlternateHosts>;
impl UploadAlternate {
    fn valid(&self) -> bool {
        self.descriptor.validate().is_ok()
            && UploadApproval::from_profiles(self.base_profile, Some(self.alternate_profile))
                .is_ok()
    }
    fn matches(&self, base: &UploadAdvertisement) -> bool {
        self.valid() && self.descriptor == base.descriptor && self.base_profile == base.profile
    }
}
pub(super) struct Incoming {
    folders: AdvertisementsMap,
    uploads: UploadOffersMap,
    alternates: UploadAlternatesMap,
}
pub(super) struct HostUpdate {
    folders: Option<Hosts>,
    uploads: Option<UploadHosts>,
    alternates: Option<AlternateHosts>,
}
pub(super) type Updates = BTreeMap<String, HostUpdate>;
fn valid_upload(
    host: &str,
    ad: &UploadAdvertisement,
    resource: &ResourceRecord,
    owner: &str,
) -> bool {
    valid_for(host, &ad.descriptor, resource, owner)
        && UploadApproval::single(ad.profile).is_ok()
        && matches!(ad.profile, UploadProfile::StreamV2 { .. })
}

#[derive(Default)]
pub(super) struct Refusals {
    resources: bool,
    devices: bool,
}
impl Refusals {
    pub(super) fn report(&self) {
        if self.resources || self.devices {
            tracing::warn!(
                code = "folder_advertisement_capacity_refused",
                resource_capacity = self.resources,
                device_capacity = self.devices,
                "Optional folder hints refused; base control retained"
            );
        }
    }
}

fn valid_for(host: &str, ad: &ExportDescriptor, resource: &ResourceRecord, owner: &str) -> bool {
    ad.validate().is_ok()
        && ad.host_device == host
        && ad.host_account == owner
        && ad.resource_public_key == resource.public_key
}
fn descriptor(approved: &ApprovedExport, publish: bool) -> ExportDescriptor {
    ExportDescriptor {
        version: 1,
        export_id: approved.id.clone(),
        export_revision: approved.revision,
        protocol: PROTOCOL.into(),
        host_account: approved.account.clone(),
        host_device: approved.device.clone(),
        resource_public_key: approved.public_key.clone(),
        root: ROOT_HANDLE.into(),
        state: if publish {
            ExportState::Active
        } else {
            ExportState::Stopped
        },
    }
}

/// Bounded by the existing resource and device tables. An unknown host at
/// capacity is refused; updates to an existing epoch never evict another host.
fn merge_hosts(
    current: Option<&Hosts>,
    incoming: &Hosts,
    resource: &ResourceRecord,
    owner: &str,
    refused: &mut Refusals,
) -> Hosts {
    let mut merged = current
        .into_iter()
        .flat_map(|hosts| hosts.iter())
        .filter(|(_, ad)| ad.resource_public_key == resource.public_key)
        .map(|(host, ad)| (host.clone(), ad.clone()))
        .collect::<Hosts>();
    for (host, next) in incoming {
        if !valid_for(host, next, resource, owner) {
            continue;
        }
        if let Some(previous) = merged.get(host) {
            if !valid_for(host, previous, resource, owner)
                || previous.export_id != next.export_id
                || next.export_revision < previous.export_revision
                || (next.export_revision == previous.export_revision
                    && (previous.state == ExportState::Stopped
                        || next.state == ExportState::Active))
            {
                continue;
            }
        } else if merged.len() >= MAX_ACCOUNT_DEVICES {
            refused.devices = true;
            continue;
        }
        merged.insert(host.clone(), next.clone());
    }
    merged
}

/// Optional malformed data is ignored independently of the valid control frame.
/// No ResourceRecord field is stripped, added, or reinterpreted here.
pub(super) fn decode_peer_frame(
    bytes: &[u8],
) -> std::result::Result<(PeerFrame, Option<Incoming>), serde_json::Error> {
    let frame: PeerFrame = serde_json::from_slice(bytes)?;
    if !matches!(
        &frame,
        PeerFrame::AccountStateSync { .. } | PeerFrame::GroupSync { .. }
    ) {
        return Ok((frame, None));
    }
    #[derive(Deserialize)]
    struct Envelope {
        #[serde(default)]
        folder_advertisements: serde_json::Value,
        #[serde(default)]
        folder_upload_offers: serde_json::Value,
        #[serde(default)]
        folder_upload_alternates: serde_json::Value,
    }
    let envelope: Envelope = serde_json::from_slice(bytes)?;
    let mut refused = Refusals::default();
    let folders = decode_optional_map(
        envelope.folder_advertisements,
        &mut refused,
        |host, ad: &ExportDescriptor| ad.validate().is_ok() && ad.host_device == host,
    );
    let uploads = decode_optional_map(
        envelope.folder_upload_offers,
        &mut refused,
        |host, ad: &UploadAdvertisement| {
            ad.descriptor.validate().is_ok()
                && ad.descriptor.host_device == host
                && UploadApproval::single(ad.profile).is_ok()
                && matches!(ad.profile, UploadProfile::StreamV2 { .. })
        },
    );
    let alternates = decode_optional_map(
        envelope.folder_upload_alternates,
        &mut refused,
        |host, ad: &UploadAlternate| ad.valid() && ad.descriptor.host_device == host,
    );
    refused.report();
    Ok((
        frame,
        (!folders.is_empty() || !uploads.is_empty() || !alternates.is_empty()).then_some(
            Incoming {
                folders,
                uploads,
                alternates,
            },
        ),
    ))
}
fn decode_optional_map<T: for<'de> Deserialize<'de>>(
    value: serde_json::Value,
    refused: &mut Refusals,
    valid: impl Fn(&str, &T) -> bool,
) -> BTreeMap<String, BTreeMap<String, T>> {
    let mut accepted = BTreeMap::new();
    let Some(rows) = value.as_object() else {
        return accepted;
    };
    if rows.len() > MAX_ACCOUNT_RESOURCES {
        refused.resources = true;
        return accepted;
    }
    for (entity, hosts) in rows {
        if resource_entity_parts(entity).is_none() {
            continue;
        }
        let Some(hosts) = hosts.as_object() else {
            continue;
        };
        if hosts.len() > MAX_ACCOUNT_DEVICES {
            refused.devices = true;
            continue;
        }
        let mut row = BTreeMap::new();
        for (host, value) in hosts {
            let Ok(ad) = serde_json::from_value::<T>(value.clone()) else {
                continue;
            };
            if valid(host, &ad) {
                row.insert(host.clone(), ad);
            }
        }
        if !row.is_empty() {
            accepted.insert(entity.clone(), row);
        }
    }
    accepted
}

/// Only hints for the exact resources in this snapshot are exposed. The
/// optional field is omitted when a base frame consumes the full wire budget.
pub(super) struct AdvertisementsView<'a, 'b> {
    pub state: &'a ServiceState,
    pub keys: Option<&'b HashSet<(&'a str, &'a str)>>,
}
impl AdvertisementsView<'_, '_> {
    pub(super) fn is_empty(&self) -> bool {
        !self.state.resources.iter().any(|resource| {
            self.includes(resource)
                && self
                    .state
                    .folder_advertisements
                    .get(&resource_entity_id(&resource.key))
                    .is_some_and(|hosts| !hosts.is_empty())
        })
    }
    fn includes(&self, resource: &ResourceRecord) -> bool {
        self.keys.is_none_or(|keys| {
            keys.contains(&(
                resource.key.app_id.as_str(),
                resource.key.resource_id.as_str(),
            ))
        })
    }
}
impl Serialize for AdvertisementsView<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for resource in &self.state.resources {
            if !self.includes(resource) {
                continue;
            }
            let entity = resource_entity_id(&resource.key);
            let Some(owner) = self.state.resource_owners.get(&entity) else {
                continue;
            };
            let Some(hosts) = self.state.folder_advertisements.get(&entity) else {
                continue;
            };
            let valid = hosts
                .iter()
                .filter(|(host, ad)| valid_for(host, ad, resource, owner))
                .collect::<BTreeMap<_, _>>();
            if !valid.is_empty() {
                map.serialize_entry(&entity, &valid)?;
            }
        }
        map.end()
    }
}

/// All caller authority checks precede this pure merge plan. Base records are
/// compared separately by the original account/group transaction.
fn plan_folders(
    state: &ServiceState,
    resource: &ResourceRecord,
    owner: &str,
    incoming: Option<&AdvertisementsMap>,
    allowed: bool,
    refused: &mut Refusals,
) -> Option<Hosts> {
    if !allowed || state.pending_resource_deletions.contains(&resource.key) {
        return None;
    }
    let entity = resource_entity_id(&resource.key);
    let incoming = incoming?.get(&entity)?;
    let previous = state.folder_advertisements.get(&entity);
    let next = merge_hosts(previous, incoming, resource, owner, refused);
    if !next.is_empty()
        && previous.is_none()
        && state.folder_advertisements.len() >= MAX_ACCOUNT_RESOURCES
    {
        refused.resources = true;
        return None;
    }
    (!next.is_empty() && previous != Some(&next)).then_some(next)
}

struct FolderRollback(BTreeMap<String, Option<Hosts>>);
impl FolderRollback {
    pub(super) fn changed(&self) -> bool {
        !self.0.is_empty()
    }
    pub(super) fn restore(self, state: &mut ServiceState) {
        for (entity, previous) in self.0 {
            match previous {
                Some(value) => {
                    state.folder_advertisements.insert(entity, value);
                }
                None => {
                    state.folder_advertisements.remove(&entity);
                }
            }
        }
    }
}
/// Revalidate against the actually accepted base records/owners, so a resource
/// deletion or losing base update cannot resurrect an advertisement.
fn install_folders(state: &mut ServiceState, updates: AdvertisementsMap) -> FolderRollback {
    let mut saved = BTreeMap::new();
    let mut refused = Refusals::default();
    // A newly accepted public key is a different resource identity. Retire only
    // old-key hints, without importing their export IDs into the new identity.
    let keys = state
        .resources
        .iter()
        .filter(|resource| !state.pending_resource_deletions.contains(&resource.key))
        .map(|resource| {
            (
                resource_entity_id(&resource.key),
                resource.public_key.as_str(),
            )
        })
        .collect::<HashMap<_, _>>();
    let replaced = state
        .folder_advertisements
        .iter()
        .filter_map(|(entity, hosts)| {
            let public_key = keys.get(entity)?;
            if hosts
                .values()
                .all(|ad| ad.resource_public_key.as_str() == *public_key)
            {
                return None;
            }
            let current = hosts
                .iter()
                .filter(|(_, ad)| ad.resource_public_key.as_str() == *public_key)
                .map(|(host, ad)| (host.clone(), ad.clone()))
                .collect::<Hosts>();
            Some((entity.clone(), current))
        })
        .collect::<Vec<_>>();
    for (entity, current) in replaced {
        saved.insert(entity.clone(), state.folder_advertisements.remove(&entity));
        if !current.is_empty() {
            state.folder_advertisements.insert(entity, current);
        }
    }
    for (entity, incoming) in updates {
        let Some(resource) = state
            .resources
            .iter()
            .find(|resource| resource_entity_id(&resource.key) == entity)
        else {
            continue;
        };
        if state.pending_resource_deletions.contains(&resource.key) {
            continue;
        }
        let Some(owner) = state.resource_owners.get(&entity) else {
            continue;
        };
        let previous = state.folder_advertisements.get(&entity);
        let next = merge_hosts(previous, &incoming, resource, owner, &mut refused);
        if !next.is_empty()
            && previous.is_none()
            && state.folder_advertisements.len() >= MAX_ACCOUNT_RESOURCES
        {
            refused.resources = true;
            continue;
        }
        if !next.is_empty() && previous != Some(&next) {
            saved
                .entry(entity.clone())
                .or_insert_with(|| state.folder_advertisements.get(&entity).cloned());
            state.folder_advertisements.insert(entity, next);
        }
    }
    refused.report();
    FolderRollback(saved)
}

pub(super) struct UploadOffersView<'a, 'b> {
    pub state: &'a ServiceState,
    pub keys: Option<&'b HashSet<(&'a str, &'a str)>>,
}
impl UploadOffersView<'_, '_> {
    pub(super) fn is_empty(&self) -> bool {
        !self.state.resources.iter().any(|resource| {
            self.keys.is_none_or(|keys| {
                keys.contains(&(
                    resource.key.app_id.as_str(),
                    resource.key.resource_id.as_str(),
                ))
            }) && self
                .state
                .folder_upload_offers
                .get(&resource_entity_id(&resource.key))
                .is_some_and(|hosts| !hosts.is_empty())
        })
    }
}
impl Serialize for UploadOffersView<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for resource in &self.state.resources {
            if self.keys.is_some_and(|keys| {
                !keys.contains(&(
                    resource.key.app_id.as_str(),
                    resource.key.resource_id.as_str(),
                ))
            }) {
                continue;
            }
            let entity = resource_entity_id(&resource.key);
            let Some(owner) = self.state.resource_owners.get(&entity) else {
                continue;
            };
            let Some(hosts) = self.state.folder_upload_offers.get(&entity) else {
                continue;
            };
            let valid = hosts
                .iter()
                .filter(|(host, offer)| {
                    valid_upload(host, offer, resource, owner)
                        && state_descriptor(self.state, &entity, host) == Some(&offer.descriptor)
                })
                .collect::<BTreeMap<_, _>>();
            if !valid.is_empty() {
                map.serialize_entry(&entity, &valid)?;
            }
        }
        map.end()
    }
}
/// Independent optional envelope field: strict old upload rows remain unchanged.
pub(super) struct UploadAlternatesView<'a, 'b> {
    pub state: &'a ServiceState,
    pub keys: Option<&'b HashSet<(&'a str, &'a str)>>,
}
impl UploadAlternatesView<'_, '_> {
    pub(super) fn is_empty(&self) -> bool {
        !self.state.resources.iter().any(|resource| {
            self.keys.is_none_or(|keys| {
                keys.contains(&(
                    resource.key.app_id.as_str(),
                    resource.key.resource_id.as_str(),
                ))
            }) && self
                .state
                .folder_upload_alternates
                .get(&resource_entity_id(&resource.key))
                .is_some_and(|hosts| !hosts.is_empty())
        })
    }
}
impl Serialize for UploadAlternatesView<'_, '_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for resource in &self.state.resources {
            if self.keys.is_some_and(|keys| {
                !keys.contains(&(
                    resource.key.app_id.as_str(),
                    resource.key.resource_id.as_str(),
                ))
            }) {
                continue;
            }
            let entity = resource_entity_id(&resource.key);
            let Some(owner) = self.state.resource_owners.get(&entity) else {
                continue;
            };
            let Some(hosts) = self.state.folder_upload_alternates.get(&entity) else {
                continue;
            };
            let valid = hosts
                .iter()
                .filter(|(host, alternate)| {
                    alternate_current(self.state, &entity, host, alternate, resource, owner)
                })
                .collect::<BTreeMap<_, _>>();
            if !valid.is_empty() {
                map.serialize_entry(&entity, &valid)?;
            }
        }
        map.end()
    }
}
fn alternate_current(
    state: &ServiceState,
    entity: &str,
    host: &str,
    alternate: &UploadAlternate,
    resource: &ResourceRecord,
    owner: &str,
) -> bool {
    state
        .folder_upload_offers
        .get(entity)
        .and_then(|rows| rows.get(host))
        .is_some_and(|base| {
            valid_upload(host, base, resource, owner)
                && alternate.matches(base)
                && state_descriptor(state, entity, host) == Some(&base.descriptor)
        })
}
fn merge_alternates(
    current: Option<&AlternateHosts>,
    incoming: &AlternateHosts,
    bases: Option<&UploadHosts>,
    folders: Option<&Hosts>,
    resource: &ResourceRecord,
    owner: &str,
    refused: &mut Refusals,
) -> AlternateHosts {
    let valid = |host: &str, alternate: &UploadAlternate| {
        bases.and_then(|rows| rows.get(host)).is_some_and(|base| {
            valid_upload(host, base, resource, owner)
                && alternate.matches(base)
                && folders.and_then(|rows| rows.get(host)) == Some(&base.descriptor)
        })
    };
    let mut merged = current.cloned().unwrap_or_default();
    merged.retain(|host, row| valid(host, row));
    for (host, next) in incoming {
        if !valid(host, next) {
            continue;
        }
        if let Some(previous) = merged.get(host) {
            if previous != next {
                continue;
            }
        } else if merged.len() >= MAX_ACCOUNT_DEVICES {
            refused.devices = true;
            continue;
        }
        merged.insert(host.clone(), next.clone());
    }
    merged
}
fn state_descriptor<'a>(
    state: &'a ServiceState,
    entity: &str,
    host: &str,
) -> Option<&'a ExportDescriptor> {
    state
        .folder_advertisements
        .get(entity)
        .and_then(|hosts| hosts.get(host))
}
/// Verify a caller's identity-only selected read against actual current
/// account/resource/catalog state. The caller already holds ServiceState.
pub(super) fn reviewed_read_current(state:&ServiceState,selected:&centeral_sdk::live_folder_catalog::ReadSelection)->bool {
    if selected.validate().is_err() || state.pending_resource_deletions.contains(&selected.resource) {
        return false;
    }
    let mut resources=state.resources.iter().filter(|r|r.key==selected.resource);
    let Some(resource)=resources.next() else {return false;};
    if resources.next().is_some() || resource.public_key!=selected.public_key {return false;}
    let entity=resource_entity_id(&resource.key);
    let Some(owner)=state.resource_owners.get(&entity) else {return false;};
    let descriptor=&selected.descriptor;
    descriptor.state==ExportState::Active
        && valid_for(&descriptor.host_device,descriptor,resource,owner)
        && state_descriptor(state,&entity,&descriptor.host_device)==Some(descriptor)
        && resource_access::current_access(state,resource).can_read
}
fn merge_uploads(
    current: Option<&UploadHosts>,
    incoming: &UploadHosts,
    folders: Option<&Hosts>,
    resource: &ResourceRecord,
    owner: &str,
    refused: &mut Refusals,
) -> UploadHosts {
    let mut merged = current.cloned().unwrap_or_default();
    merged.retain(|host, ad| valid_upload(host, ad, resource, owner));
    for (host, next) in incoming {
        if !valid_upload(host, next, resource, owner)
            || folders.and_then(|rows| rows.get(host)) != Some(&next.descriptor)
        {
            continue;
        }
        if let Some(previous) = merged.get(host) {
            let old = &previous.descriptor;
            let new = &next.descriptor;
            if old.export_id != new.export_id
                || new.export_revision < old.export_revision
                || (new.export_revision == old.export_revision
                    && (previous.profile != next.profile || old.state == ExportState::Stopped))
            {
                continue;
            }
        } else if merged.len() >= MAX_ACCOUNT_DEVICES {
            refused.devices = true;
            continue;
        }
        merged.insert(host.clone(), next.clone());
    }
    merged
}
/// The existing account/group transaction supplies authenticated owner admission.
pub(super) fn plan_resource(
    state: &ServiceState,
    resource: &ResourceRecord,
    owner: &str,
    incoming: Option<&Incoming>,
    allowed: bool,
    refused: &mut Refusals,
) -> Option<HostUpdate> {
    if !allowed || state.pending_resource_deletions.contains(&resource.key) {
        return None;
    }
    let incoming = incoming?;
    let folders = plan_folders(
        state,
        resource,
        owner,
        Some(&incoming.folders),
        allowed,
        refused,
    );
    let entity = resource_entity_id(&resource.key);
    let uploads = incoming.uploads.get(&entity).and_then(|hosts| {
        let previous = state.folder_upload_offers.get(&entity);
        let next = merge_uploads(
            previous,
            hosts,
            folders
                .as_ref()
                .or_else(|| state.folder_advertisements.get(&entity)),
            resource,
            owner,
            refused,
        );
        if previous.is_none()
            && !next.is_empty()
            && state.folder_upload_offers.len() >= MAX_ACCOUNT_RESOURCES
        {
            refused.resources = true;
            return None;
        }
        (!next.is_empty() && previous != Some(&next)).then_some(next)
    });
    let alternates = incoming.alternates.get(&entity).and_then(|hosts| {
        let previous = state.folder_upload_alternates.get(&entity);
        let next = merge_alternates(
            previous,
            hosts,
            uploads
                .as_ref()
                .or_else(|| state.folder_upload_offers.get(&entity)),
            folders
                .as_ref()
                .or_else(|| state.folder_advertisements.get(&entity)),
            resource,
            owner,
            refused,
        );
        if previous.is_none()
            && !next.is_empty()
            && state.folder_upload_alternates.len() >= MAX_ACCOUNT_RESOURCES
        {
            refused.resources = true;
            return None;
        }
        (!next.is_empty() && previous != Some(&next)).then_some(next)
    });
    (folders.is_some() || uploads.is_some() || alternates.is_some()).then_some(HostUpdate {
        folders,
        uploads,
        alternates,
    })
}
pub(super) struct Rollback {
    folders: FolderRollback,
    uploads: BTreeMap<String, Option<UploadHosts>>,
    alternates: BTreeMap<String, Option<AlternateHosts>>,
}
impl Rollback {
    pub(super) fn changed(&self) -> bool {
        self.folders.changed() || !self.uploads.is_empty() || !self.alternates.is_empty()
    }
    pub(super) fn restore(self, state: &mut ServiceState) {
        self.folders.restore(state);
        for (entity, previous) in self.alternates {
            match previous {
                Some(rows) => {
                    state.folder_upload_alternates.insert(entity, rows);
                }
                None => {
                    state.folder_upload_alternates.remove(&entity);
                }
            }
        }
        for (entity, previous) in self.uploads {
            match previous {
                Some(rows) => {
                    state.folder_upload_offers.insert(entity, rows);
                }
                None => {
                    state.folder_upload_offers.remove(&entity);
                }
            }
        }
    }
}
pub(super) fn install(state: &mut ServiceState, updates: Updates) -> Rollback {
    let mut folders = AdvertisementsMap::new();
    let mut uploads = UploadOffersMap::new();
    let mut alternates = UploadAlternatesMap::new();
    for (entity, update) in updates {
        if let Some(rows) = update.folders {
            folders.insert(entity.clone(), rows);
        }
        if let Some(rows) = update.uploads {
            uploads.insert(entity.clone(), rows);
        }
        if let Some(rows) = update.alternates {
            alternates.insert(entity, rows);
        }
    }
    let folder_rollback = install_folders(state, folders);
    let mut saved = BTreeMap::new();
    let mut refused = Refusals::default();
    // The accepted base identity and descriptor, not optional incoming data,
    // determine whether a saved offer is eligible to survive a replacement.
    let entities = state
        .folder_upload_offers
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    for entity in entities {
        let original = state
            .folder_upload_offers
            .get(&entity)
            .cloned()
            .unwrap_or_default();
        let resource = state.resources.iter().find(|row| {
            resource_entity_id(&row.key) == entity
                && !state.pending_resource_deletions.contains(&row.key)
        });
        let retained = original
            .iter()
            .filter(|(host, offer)| {
                resource.is_some_and(|resource| {
                    state
                        .resource_owners
                        .get(&entity)
                        .is_some_and(|owner| valid_upload(host, offer, resource, owner))
                }) && state_descriptor(state, &entity, host).is_some_and(|ad| {
                    ad.export_id == offer.descriptor.export_id
                        && ad.export_revision == offer.descriptor.export_revision
                })
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<UploadHosts>();
        if retained != original {
            saved.insert(entity.clone(), Some(original));
            if retained.is_empty() {
                state.folder_upload_offers.remove(&entity);
            } else {
                state.folder_upload_offers.insert(entity, retained);
            }
        }
    }
    for (entity, hosts) in uploads {
        let Some(resource) = state.resources.iter().find(|row| {
            resource_entity_id(&row.key) == entity
                && !state.pending_resource_deletions.contains(&row.key)
        }) else {
            continue;
        };
        let Some(owner) = state.resource_owners.get(&entity) else {
            continue;
        };
        let previous = state.folder_upload_offers.get(&entity);
        let next = merge_uploads(
            previous,
            &hosts,
            state.folder_advertisements.get(&entity),
            resource,
            owner,
            &mut refused,
        );
        if !next.is_empty()
            && previous.is_none()
            && state.folder_upload_offers.len() >= MAX_ACCOUNT_RESOURCES
        {
            refused.resources = true;
            continue;
        }
        if !next.is_empty() && previous != Some(&next) {
            saved
                .entry(entity.clone())
                .or_insert_with(|| previous.cloned());
            state.folder_upload_offers.insert(entity, next);
        }
    }
    let mut saved_alternates = BTreeMap::new();
    // Removal/rekey/Stop is determined by accepted base state, never omission.
    for entity in state
        .folder_upload_alternates
        .keys()
        .cloned()
        .collect::<Vec<_>>()
    {
        let original = state
            .folder_upload_alternates
            .get(&entity)
            .cloned()
            .unwrap_or_default();
        let resource = state.resources.iter().find(|row| {
            resource_entity_id(&row.key) == entity
                && !state.pending_resource_deletions.contains(&row.key)
        });
        let retained = original
            .iter()
            .filter(|(host, row)| {
                resource.is_some_and(|resource| {
                    state.resource_owners.get(&entity).is_some_and(|owner| {
                        alternate_current(state, &entity, host, row, resource, owner)
                    })
                })
            })
            .map(|(host, row)| (host.clone(), row.clone()))
            .collect::<AlternateHosts>();
        if retained != original {
            saved_alternates.insert(entity.clone(), Some(original));
            if retained.is_empty() {
                state.folder_upload_alternates.remove(&entity);
            } else {
                state.folder_upload_alternates.insert(entity, retained);
            }
        }
    }
    for (entity, incoming) in alternates {
        let Some(resource) = state.resources.iter().find(|row| {
            resource_entity_id(&row.key) == entity
                && !state.pending_resource_deletions.contains(&row.key)
        }) else {
            continue;
        };
        let Some(owner) = state.resource_owners.get(&entity) else {
            continue;
        };
        let previous = state.folder_upload_alternates.get(&entity);
        let next = merge_alternates(
            previous,
            &incoming,
            state.folder_upload_offers.get(&entity),
            state.folder_advertisements.get(&entity),
            resource,
            owner,
            &mut refused,
        );
        if !next.is_empty()
            && previous.is_none()
            && state.folder_upload_alternates.len() >= MAX_ACCOUNT_RESOURCES
        {
            refused.resources = true;
            continue;
        }
        if !next.is_empty() && previous != Some(&next) {
            saved_alternates
                .entry(entity.clone())
                .or_insert_with(|| previous.cloned());
            state.folder_upload_alternates.insert(entity, next);
        }
    }
    refused.report();
    Rollback {
        folders: folder_rollback,
        uploads: saved,
        alternates: saved_alternates,
    }
}

#[cfg(any(test, all(target_os = "linux", feature = "desktop"),all(feature="mesh-core",any(target_os="linux",target_os="android"))))]
pub(super) fn folder_export_descriptor(
    state: &ServiceState,
    resource: &ResourceKey,
    public_key: &str,
    host_device: &str,
) -> Result<Option<ExportDescriptor>> {
    let record = state
        .resources
        .iter()
        .find(|record| record.key == *resource && record.public_key == public_key)
        .ok_or("Original folder resource changed")?;
    let entity = resource_entity_id(resource);
    let owner = state
        .resource_owners
        .get(&entity)
        .ok_or("Original folder resource owner is unavailable")?;
    let Some(ad) = state
        .folder_advertisements
        .get(&entity)
        .and_then(|hosts| hosts.get(host_device))
    else {
        return Ok(None);
    };
    if ad.validate().is_err() || ad.host_device != host_device {
        return Err("Stored folder ordering is invalid".into());
    }
    if ad.resource_public_key != record.public_key {
        return Ok(None);
    }
    if !valid_for(host_device, ad, record, owner) {
        return Err("Stored folder ordering is invalid".into());
    }
    Ok(Some(ad.clone()))
}

impl CenteralService {
    pub(super) async fn folder_export_catalog(&self, app_id: &str) -> Response {
        let state = self.state.lock().await;
        if !state.apps.iter().any(|app| app.id == app_id) {
            return rejected(
                "app_unregistered",
                "Register this application before listing shared folders",
            );
        }
        #[derive(Serialize)]
        struct Entry<'a> {
            resource: &'a ResourceRecord,
            descriptor: &'a ExportDescriptor,
        }
        let mut entries = Vec::new();
        let mut encoded = 2usize;
        for resource in &state.resources {
            if resource.key.app_id != app_id
                || state.pending_resource_deletions.contains(&resource.key)
                || !resource_access::current_access(&state, resource).can_read
            {
                continue;
            }
            let entity = resource_entity_id(&resource.key);
            let Some(owner) = state.resource_owners.get(&entity) else {
                continue;
            };
            let Some(hosts) = state.folder_advertisements.get(&entity) else {
                continue;
            };
            for (host, ad) in hosts {
                if ad.state != ExportState::Active || !valid_for(host, ad, resource, owner) {
                    continue;
                }
                let separator = usize::from(!entries.is_empty());
                let Some(remaining) =
                    MAX_LIST_RESPONSE_BYTES.checked_sub(encoded.saturating_add(separator))
                else {
                    return rejected(
                        "response_limit",
                        "Shared folder catalog exceeds IPC list budget",
                    );
                };
                let Ok(size) = serialized_size_with_limit(
                    &Entry {
                        resource,
                        descriptor: ad,
                    },
                    remaining,
                ) else {
                    return rejected(
                        "response_limit",
                        "Shared folder catalog exceeds IPC list budget",
                    );
                };
                encoded += separator + size;
                entries.push(FolderCatalogEntry {
                    resource: resource.clone(),
                    descriptor: ad.clone(),
                });
            }
        }
        Response::FolderExports(entries)
    }

    pub(super) async fn folder_upload_offer_catalog(
        &self,
        app_id: &str,
        supported_max_chunk_bytes: Option<u32>,
        include_large_chunks: Option<bool>,
    ) -> Response {
        let ceiling =
            supported_max_chunk_bytes.unwrap_or(centeral_sdk::live_folder::MAX_CHUNK_BYTES as u32);
        if centeral_sdk::live_folder_upload::validate_chunk_limit(ceiling).is_err()
            || (include_large_chunks == Some(true)
                && ceiling != centeral_sdk::live_folder_upload::STREAM_CHUNK_BYTES)
        {
            return rejected("invalid_upload_support", "Unsupported upload chunk ceiling");
        }
        let state = self.state.lock().await;
        if !state.apps.iter().any(|app| app.id == app_id) {
            return rejected(
                "app_unregistered",
                "Register this application before listing upload offers",
            );
        }
        let mut entries = Vec::new();
        let mut encoded = 2usize;
        for resource in &state.resources {
            if resource.key.app_id != app_id
                || state.pending_resource_deletions.contains(&resource.key)
                || !resource_access::current_access(&state, resource).can_read
            {
                continue;
            }
            let entity = resource_entity_id(&resource.key);
            let Some(owner) = state.resource_owners.get(&entity) else {
                continue;
            };
            let Some(hosts) = state.folder_upload_offers.get(&entity) else {
                continue;
            };
            for (host, ad) in hosts {
                if ad.descriptor.state != ExportState::Active
                    || !valid_upload(host, ad, resource, owner)
                    || state_descriptor(&state, &entity, host) != Some(&ad.descriptor)
                    || ad.profile.limits().max_chunk_bytes > ceiling
                {
                    continue;
                }
                let alternate = (include_large_chunks == Some(true))
                    .then(|| {
                        state
                            .folder_upload_alternates
                            .get(&entity)
                            .and_then(|rows| rows.get(host))
                    })
                    .flatten()
                    .filter(|alternate| {
                        alternate_current(&state, &entity, host, alternate, resource, owner)
                    });
                let entry = FolderUploadOffer {
                    resource: resource.clone(),
                    descriptor: ad.descriptor.clone(),
                    profile: alternate.map_or(ad.profile, |alternate| alternate.alternate_profile),
                };
                let separator = usize::from(!entries.is_empty());
                let Some(remaining) =
                    MAX_LIST_RESPONSE_BYTES.checked_sub(encoded.saturating_add(separator))
                else {
                    return rejected("response_limit", "Upload offers exceed IPC list budget");
                };
                let Ok(size) = serialized_size_with_limit(&entry, remaining) else {
                    return rejected("response_limit", "Upload offers exceed IPC list budget");
                };
                encoded += separator + size;
                entries.push(entry);
            }
        }
        Response::FolderUploadOffers(entries)
    }

    pub(super) async fn publish_folder_export(
        &self,
        approved: &ApprovedExport,
        publish: bool,
    ) -> Result<()> {
        self.publish_folder_export_checked(approved, publish, None)
            .await?
            .strict()
    }

    /// The retained native host can be active before every discovery hint is sent.
    /// This distinguishes that local commit from notification delivery without
    /// changing the strict publication contract used by other callers.
    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(super) async fn publish_local_folder_export(
        &self,
        approved: &ApprovedExport,
    ) -> Result<super::folder_stop_notification::PublicationOutcome> {
        let outcome = self
            .publish_folder_export_checked(approved, true, None)
            .await?;
        if !outcome.published {
            return Err("Original folder publication was not committed".into());
        }
        Ok(outcome)
    }

    pub(super) async fn publish_reviewed_folder_export(
        &self,
        approved: &ApprovedExport,
        audience: &super::folder_read_audience::FolderAudience,
        stopped: &watch::Sender<bool>,
    ) -> Result<()> {
        self.publish_folder_export_checked(approved, true, Some((audience, stopped)))
            .await?
            .strict()
    }

    #[cfg(all(target_os = "linux", feature = "desktop"))]
    pub(super) async fn withdraw_folder_export(
        &self,
        approved: &ApprovedExport,
    ) -> Result<super::folder_stop_notification::WithdrawalOutcome> {
        let outcome = self
            .publish_folder_export_checked(approved, false, None)
            .await?;
        if !outcome.published {
            return Ok(super::folder_stop_notification::WithdrawalOutcome::NotPublished);
        }
        let pending = if outcome.notified {
            None
        } else {
            Some(Box::new(
                outcome
                    .withdrawal
                    .ok_or("Original withdrawal recovery proof unavailable")?,
            ))
        };
        Ok(super::folder_stop_notification::WithdrawalOutcome::Published { pending })
    }

    async fn publish_folder_export_checked(
        &self,approved:&ApprovedExport,publish:bool,
        reviewed:Option<(&super::folder_read_audience::FolderAudience,&watch::Sender<bool>)>,
    )->Result<super::folder_stop_notification::PublicationOutcome>{
        self.publish_folder_export_inner(approved,publish,reviewed,None).await
    }
    #[cfg(all(feature="mesh-core",any(target_os="android",all(test,target_os="linux"))))]
    pub(super) async fn withdraw_cold_reviewed_read(&self,approved:&ApprovedExport,old_instance:&str,root:&str)->Result<()>{
        self.publish_folder_export_inner(approved,false,None,Some((old_instance,root))).await?;
        Ok(())
    }
    async fn publish_folder_export_inner(
        &self,approved:&ApprovedExport,publish:bool,
        reviewed:Option<(&super::folder_read_audience::FolderAudience,&watch::Sender<bool>)>,
        cold:Option<(&str,&str)>,
    )->Result<super::folder_stop_notification::PublicationOutcome>{
        let value = descriptor(approved, publish);
        value
            .validate()
            .map_err(|_| "Invalid folder advertisement identity")?;
        let (notify, groups, withdrawal) = {
            let mut state = self.state.lock().await;
            let mut apply = || -> Result<(bool, Vec<String>, Option<super::folder_stop_notification::PendingWithdrawal>)> {
                // This original lease read guard linearizes the final local
                // mutation against request_stop's send_replace. It drops before
                // any notification await and never acquires another stop guard.
                let _stop_guard = if let Some((audience, stopped)) = reviewed {
                    let guard = stopped.borrow();
                    if *guard { return Err("Shared folder is stopping".into()); }
                    super::folder_read_audience::confirm(&state, approved, audience)?;
                    Some(guard)
                } else { None };
                if let Some((old_instance,root))=cold{
                    if publish||reviewed.is_some(){return Err("Cold READ cannot publish".into())}
                    #[cfg(all(feature="mesh-core",any(target_os="android",all(test,target_os="linux"))))]
                    self.validate_cold_read(&state,approved,old_instance,root)?;
                    #[cfg(not(all(feature="mesh-core",any(target_os="android",all(test,target_os="linux")))))]
                    {let _=(old_instance,root);return Err("Cold READ recovery unavailable".into())}
                }else{self.validate_folder_publication(&state, approved, publish)?;}
                let entity = resource_entity_id(&approved.resource);
                let previous = state.folder_advertisements.get(&entity).cloned();
                let previous_uploads = state.folder_upload_offers.get(&entity).cloned();
                let previous_alternates = state.folder_upload_alternates.get(&entity).cloned();
                let current = previous.as_ref().and_then(|hosts| hosts.get(&approved.device))
                    .filter(|ad| ad.resource_public_key == approved.public_key);
                // Cleanup of a never-published approval must not allocate ordering.
                if !publish && current.is_none() { return Ok((false, Vec::new(), None)); }
                if let Some(current) = current {
                    if current.export_id != value.export_id || current.host_account != value.host_account
                        || current.host_device != value.host_device
                        || current.resource_public_key != value.resource_public_key || current.validate().is_err() {
                        if !publish { return Ok((false, Vec::new(), None)); }
                        return Err("Another folder export owns this device entry".into());
                    }
                    if !publish && current.export_revision != value.export_revision { return Ok((false, Vec::new(), None)); }
                    if publish && current != &value && (current.export_revision > value.export_revision
                        || (current.export_revision == value.export_revision && current.state == ExportState::Stopped)) {
                        return Err("The folder advertisement epoch already stopped or advanced".into());
                    }
                }
                let groups = state.groups.iter().filter(|group| group.resources.contains(&approved.resource)
                    && unique_group_member_index(group, &approved.account).ok().flatten()
                        .is_some_and(|index| group.members[index].role == GroupRole::Admin))
                    .map(|group| group.id.clone()).collect::<Vec<_>>();
                let approval = if publish { self.folder_upload_publication_approval(&state, approved)? } else { None };
                let profile = if publish {
                    approval.map(|approval| approval.base()).filter(|profile| matches!(profile, UploadProfile::StreamV2 { .. }))
                } else {
                    previous_uploads.as_ref().and_then(|rows| rows.get(&approved.device))
                        .filter(|ad| ad.descriptor.export_id == approved.id && ad.descriptor.export_revision == approved.revision
                            && ad.descriptor.resource_public_key == approved.public_key).map(|ad| ad.profile)
                };
                let mut next_uploads = previous_uploads.clone().unwrap_or_default();
                next_uploads.retain(|_, ad| ad.descriptor.resource_public_key == approved.public_key);
                if let Some(profile) = profile {
                    profile.validate().map_err(|_| "Invalid approved upload profile")?;
                    if previous_uploads.is_none() && state.folder_upload_offers.len() >= MAX_ACCOUNT_RESOURCES {
                        return Err("Upload offer resource capacity is full".into());
                    }
                    if !next_uploads.contains_key(&approved.device) && next_uploads.len() >= MAX_ACCOUNT_DEVICES {
                        return Err("Upload offer device capacity is full".into());
                    }
                    if let Some(old) = next_uploads.get(&approved.device)
                        && old.descriptor.export_revision == approved.revision && old.profile != profile {
                        return Err("Approved upload profile changed within its epoch".into());
                    }
                    next_uploads.insert(approved.device.clone(), UploadAdvertisement { descriptor: value.clone(), profile });
                } else { next_uploads.remove(&approved.device); }
                let mut next_alternates = previous_alternates.clone().unwrap_or_default();
                next_alternates.retain(|_, ad| ad.descriptor.resource_public_key == approved.public_key);
                let alternate = if publish { approval.and_then(|approval| approval.alternate()) } else {
                    previous_alternates.as_ref().and_then(|rows| rows.get(&approved.device))
                        .filter(|row| row.descriptor.export_id == approved.id && row.descriptor.export_revision == approved.revision
                            && row.descriptor.resource_public_key == approved.public_key).map(|row| row.alternate_profile)
                };
                if let Some(alternate_profile) = alternate {
                    let base = next_uploads.get(&approved.device).ok_or("Original base upload offer unavailable")?;
                    let next = UploadAlternate { descriptor: value.clone(), base_profile: base.profile, alternate_profile };
                    if !next.matches(base) { return Err("Original alternate approval changed".into()); }
                    if previous_alternates.is_none() && state.folder_upload_alternates.len() >= MAX_ACCOUNT_RESOURCES {
                        return Err("Upload alternate resource capacity is full".into());
                    }
                    if !next_alternates.contains_key(&approved.device) && next_alternates.len() >= MAX_ACCOUNT_DEVICES {
                        return Err("Upload alternate device capacity is full".into());
                    }
                    if let Some(old) = next_alternates.get(&approved.device)
                        && old.descriptor.export_revision == approved.revision
                        && (old.base_profile != next.base_profile || old.alternate_profile != next.alternate_profile) {
                        return Err("Approved upload alternate changed within its epoch".into());
                    }
                    next_alternates.insert(approved.device.clone(), next);
                } else { next_alternates.remove(&approved.device); }
                if current == Some(&value) && previous_uploads.as_ref().is_none_or(|old| old == &next_uploads)
                    && (previous_uploads.is_some() || next_uploads.is_empty())
                    && previous_alternates.as_ref().is_none_or(|old| old == &next_alternates)
                    && (previous_alternates.is_some() || next_alternates.is_empty()) {
                    if publish { return Ok((true, groups, None)); }
                    if let Some(pending) = super::folder_stop_notification::current(&state, approved) {
                        return Ok((true, groups, Some(pending.clone())));
                    }
                    if !self.folder_withdrawal_has_recipients(&state, &groups)
                        && state.folder_stop_notifications.get(&entity).and_then(|hosts| hosts.get(&approved.device)).is_none() {
                        return Ok((true, groups, None));
                    }
                }
                if previous.is_none() && state.folder_advertisements.len() >= MAX_ACCOUNT_RESOURCES {
                    return Err("Folder advertisement resource capacity is full".into());
                }
                let mut next = previous.as_ref().into_iter().flat_map(|hosts| hosts.iter())
                    .filter(|(_, ad)| ad.resource_public_key == approved.public_key)
                    .map(|(host, ad)| (host.clone(), ad.clone())).collect::<Hosts>();
                if !next.contains_key(&approved.device) && next.len() >= MAX_ACCOUNT_DEVICES {
                    return Err("Folder advertisement device capacity is full".into());
                }
                next.insert(approved.device.clone(), value.clone());
                let group_revisions = groups.iter().map(|id| (id.clone(), GroupRevisionMetadata::snapshot(&state, id))).collect::<Vec<_>>();
                let resource = state.resources.iter().find(|resource| resource.key == approved.resource).ok_or("Original folder resource is unavailable")?.clone();
                let previous_pending = state.folder_stop_notifications.get(&entity).cloned();
                let withdrawal = if publish {
                    // A successfully persisted successor publication retires
                    // obsolete local debt as superseded, never as delivered.
                    if let Some(hosts) = state.folder_stop_notifications.get_mut(&entity) {
                        hosts.remove(&approved.device);
                        if hosts.is_empty() { state.folder_stop_notifications.remove(&entity); }
                    }
                    None
                } else if previous_pending.as_ref().is_some_and(|hosts| hosts.contains_key(&approved.device))
                    || self.folder_withdrawal_has_recipients(&state, &groups) {
                    Some(super::folder_stop_notification::install(&mut state, approved, &value)?)
                } else { None };
                state.folder_advertisements.insert(entity.clone(), next);
                if next_uploads.is_empty() { state.folder_upload_offers.remove(&entity); }
                else { state.folder_upload_offers.insert(entity.clone(), next_uploads); }
                if next_alternates.is_empty() { state.folder_upload_alternates.remove(&entity); }
                else { state.folder_upload_alternates.insert(entity.clone(), next_alternates); }
                let events = broadcast_event_with_rollback(&mut state, Event::ResourceChanged(resource));
                let committed = (|| -> Result<()> {
                    for group in &groups { Self::touch_group_revision(&mut state, group)?; }
                    self.persist(&state)
                })();
                if committed.is_err() {
                    match previous { Some(previous) => { state.folder_advertisements.insert(entity.clone(), previous); }
                        None => { state.folder_advertisements.remove(&entity); } }
                    match previous_uploads { Some(rows) => { state.folder_upload_offers.insert(entity.clone(), rows); }
                        None => { state.folder_upload_offers.remove(&entity); } }
                    match previous_alternates { Some(rows) => { state.folder_upload_alternates.insert(entity.clone(), rows); }
                        None => { state.folder_upload_alternates.remove(&entity); } }
                    match previous_pending { Some(previous) => { state.folder_stop_notifications.insert(entity.clone(), previous); }
                        None => { state.folder_stop_notifications.remove(&entity); } }
                    for (id, previous) in group_revisions { previous.restore(&mut state, &id); }
                    restore_broadcast_events(&mut state, events);
                    return Err("Folder advertisement could not be saved".into());
                }
                Ok((true, groups, withdrawal))
            };
            let outcome = if publish {
                self.folder_reads.with_active_admission(&mut apply)?
            } else {
                apply()?
            };
            if !publish && outcome.0 {
                // persist() keeps post-rename state authoritative even if its
                // directory fsync failed. Mint no local-retirement proof until
                // this explicit retryable crash-durability barrier succeeds.
                self.sync_folder_withdrawal_barrier()?;
            }
            outcome
        };
        if let Some(withdrawal) = withdrawal {
            let notified = self.deliver_folder_withdrawal(&withdrawal).await.is_ok();
            return Ok(super::folder_stop_notification::PublicationOutcome {
                notified,
                #[cfg(all(target_os = "linux", feature = "desktop"))]
                published: true,
                #[cfg(all(target_os = "linux", feature = "desktop"))]
                withdrawal: Some(withdrawal),
            });
        }
        let mut pending = notify
            && self
                .broadcast_current_account_state_with_folder_status(true)
                .await
                .is_err();
        for group in groups {
            pending |= self
                .broadcast_group_with_folder_status(&group, true)
                .await
                .is_err();
        }
        if pending {
            tracing::warn!(
                code = "folder_advertisement_notification_pending",
                "Folder hint saved locally; notification remains pending"
            );
        }
        Ok(super::folder_stop_notification::PublicationOutcome {
            notified: !pending,
            #[cfg(all(target_os = "linux", feature = "desktop"))]
            published: notify,
            #[cfg(all(target_os = "linux", feature = "desktop"))]
            withdrawal: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use centeral_sdk::protocol::{AppRegistration, ResourceRegistration};
    fn merge(
        current: Option<&Hosts>,
        incoming: &Hosts,
        resource: &ResourceRecord,
        owner: &str,
    ) -> Hosts {
        merge_hosts(current, incoming, resource, owner, &mut Refusals::default())
    }
    fn require(value: bool, message: &str) -> Result<()> {
        if value { Ok(()) } else { Err(message.into()) }
    }
    fn full_metadata() -> BTreeMap<String, String> {
        (0..MAX_RESOURCE_METADATA_ENTRIES)
            .map(|i| (format!("m{i:03}"), "v".repeat(508)))
            .collect()
    }
    async fn receive(service: &CenteralService, peer: [u8; 32], bytes: &[u8]) -> Result<()> {
        let (frame, ads) = decode_peer_frame(bytes).map_err(|error| error.to_string())?;
        service
            .handle_peer_frame_with_folder_ads(peer, frame, ads)
            .await;
        Ok(())
    }

    #[test]
    fn reserved_merge_preserves_stopped_order_and_rejects_identity_or_unrelated_changes() {
        let owner = "a".repeat(64);
        let approved = ApprovedExport {
            id: "export".into(),
            revision: 3,
            account: owner.clone(),
            device: "b".repeat(64),
            app: "app".into(),
            resource: ResourceKey {
                app_id: "app".into(),
                resource_id: "folder".into(),
            },
            public_key: "c".repeat(64),
            root_identity: "test-only-reviewed-root".into(),
        };
        let resource = ResourceRecord {
            key: approved.resource.clone(),
            display_name: "Folder".into(),
            kind: ResourceKind::KeyValue,
            public_key: approved.public_key.clone(),
            metadata: full_metadata(),
        };
        assert_eq!(resource.metadata.len(), MAX_RESOURCE_METADATA_ENTRIES);
        assert_eq!(
            resource
                .metadata
                .iter()
                .map(|(key, value)| key.len() + value.len())
                .sum::<usize>(),
            MAX_RESOURCE_METADATA_BYTES
        );
        assert!(valid_resource_record_shape(&resource));
        let active = descriptor(&approved, true);
        let stopped = descriptor(&approved, false);
        let active_hosts = Hosts::from([(approved.device.clone(), active.clone())]);
        let stopped_hosts = Hosts::from([(approved.device.clone(), stopped.clone())]);
        assert_eq!(
            merge(Some(&active_hosts), &stopped_hosts, &resource, &owner),
            stopped_hosts
        );
        assert_eq!(
            merge(Some(&stopped_hosts), &active_hosts, &resource, &owner),
            stopped_hosts
        );
        assert_eq!(
            merge(Some(&stopped_hosts), &Hosts::new(), &resource, &owner),
            stopped_hosts
        );
        let mut unrelated = active.clone();
        unrelated.export_id = "another-export".into();
        assert_eq!(
            merge(
                Some(&stopped_hosts),
                &Hosts::from([(approved.device.clone(), unrelated)]),
                &resource,
                &owner
            ),
            stopped_hosts
        );
        let mut next = active.clone();
        next.export_revision += 1;
        let next_hosts = Hosts::from([(approved.device.clone(), next)]);
        assert_eq!(
            merge(Some(&stopped_hosts), &next_hosts, &resource, &owner),
            next_hosts
        );
        assert_eq!(
            merge(
                Some(&stopped_hosts),
                &next_hosts,
                &resource,
                &"d".repeat(64)
            ),
            stopped_hosts
        );
        let mut full = Hosts::new();
        for i in 0..MAX_ACCOUNT_DEVICES {
            let mut ad = stopped.clone();
            ad.host_device = format!("{i:064x}");
            full.insert(ad.host_device.clone(), ad);
        }
        let mut refused = Refusals::default();
        assert_eq!(
            merge_hosts(Some(&full), &active_hosts, &resource, &owner, &mut refused),
            full
        );
        assert!(refused.devices && !refused.resources);
        let mut updated = full.values().next().unwrap().clone();
        updated.export_revision += 1;
        let result = merge(
            Some(&full),
            &Hosts::from([(updated.host_device.clone(), updated.clone())]),
            &resource,
            &owner,
        );
        assert_eq!(result.len(), MAX_ACCOUNT_DEVICES);
        assert_eq!(result.get(&updated.host_device), Some(&updated));

        let entity = resource_entity_id(&resource.key);
        let mut state = ServiceState {
            local_public_key: owner.clone(),
            ..Default::default()
        };
        state.resources.push(resource.clone());
        state.resource_owners.insert(entity.clone(), owner.clone());
        let fingerprint = resource_state_fingerprint(&state);
        state
            .folder_advertisements
            .insert(entity.clone(), stopped_hosts.clone());
        let offer = UploadAdvertisement {
            descriptor: stopped.clone(),
            profile: UploadProfile::streaming(),
        };
        state.folder_upload_offers.insert(
            entity.clone(),
            UploadHosts::from([(approved.device.clone(), offer.clone())]),
        );
        assert_eq!(resource_state_fingerprint(&state), fingerprint);
        let wire = CenteralService::encode_account_state_frame(&state).unwrap();
        let legacy: PeerFrame = serde_json::from_slice(&wire).unwrap();
        match &legacy {
            PeerFrame::AccountStateSync { resources, .. } => {
                assert_eq!(resources, &vec![resource.clone()])
            }
            _ => panic!("wrong frame"),
        }
        let (_, ads) = decode_peer_frame(&wire).unwrap();
        let ads = ads.unwrap();
        assert_eq!(ads.folders.get(&entity), Some(&stopped_hosts));
        assert_eq!(
            ads.uploads
                .get(&entity)
                .and_then(|rows| rows.get(&approved.device)),
            Some(&offer)
        );
        let changed = UploadAdvertisement {
            profile: UploadProfile::StreamV2 {
                limits: centeral_sdk::live_folder_upload::UploadLimits {
                    max_file_bytes: centeral_sdk::live_folder_upload::MAX_FILE_BYTES + 1,
                    ..UploadProfile::streaming().limits()
                },
            },
            ..offer.clone()
        };
        assert_eq!(
            merge_uploads(
                Some(&UploadHosts::from([(
                    approved.device.clone(),
                    offer.clone()
                )])),
                &UploadHosts::from([(approved.device.clone(), changed)]),
                Some(&stopped_hosts),
                &resource,
                &owner,
                &mut Refusals::default()
            )
            .get(&approved.device),
            Some(&offer)
        );
        assert!(
            decode_peer_frame(&encode_peer_frame(&legacy).unwrap())
                .unwrap()
                .1
                .is_none()
        );
        assert_eq!(state.resources, vec![resource.clone()]);
        let mut malformed: serde_json::Value = serde_json::from_slice(&wire).unwrap();
        malformed["folder_advertisements"] = serde_json::json!({});
        malformed["folder_advertisements"][&entity][&approved.device] =
            serde_json::json!({"unsupported": true});
        let (base, ads) = decode_peer_frame(&serde_json::to_vec(&malformed).unwrap()).unwrap();
        let ads = ads.unwrap();
        assert!(ads.folders.is_empty());
        assert_eq!(
            ads.uploads
                .get(&entity)
                .and_then(|rows| rows.get(&approved.device)),
            Some(&offer)
        );
        match base {
            PeerFrame::AccountStateSync { resources, .. } => {
                assert_eq!(resources, vec![resource.clone()])
            }
            _ => panic!("optional field blocked base"),
        }
        let reloaded: ServiceState =
            serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        assert_eq!(reloaded.folder_advertisements, state.folder_advertisements);
        assert_eq!(reloaded.folder_upload_offers, state.folder_upload_offers);
        assert_eq!(
            folder_export_descriptor(
                &reloaded,
                &approved.resource,
                &approved.public_key,
                &approved.device
            )
            .unwrap(),
            Some(stopped)
        );
        // The optional alternate never alters the old strict base row.
        let approval = UploadApproval::with_large_chunks();
        let base = UploadAdvertisement {
            profile: approval.base(),
            ..offer.clone()
        };
        let alternate = UploadAlternate {
            descriptor: base.descriptor.clone(),
            base_profile: base.profile,
            alternate_profile: approval.alternate().unwrap(),
        };
        let mut dual: ServiceState =
            serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        dual.folder_upload_offers.insert(
            entity.clone(),
            UploadHosts::from([(approved.device.clone(), base.clone())]),
        );
        dual.folder_upload_alternates.insert(
            entity.clone(),
            AlternateHosts::from([(approved.device.clone(), alternate.clone())]),
        );
        let encoded = CenteralService::encode_account_state_frame(&dual).unwrap();
        let old_base: PeerFrame = serde_json::from_slice(&encoded).unwrap();
        let envelope: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        let old_row: UploadAdvertisement = serde_json::from_value(
            envelope["folder_upload_offers"][&entity][&approved.device].clone(),
        )
        .unwrap();
        assert_eq!(old_row, base);
        assert_eq!(
            serde_json::to_vec(&old_row).unwrap(),
            serde_json::to_vec(&base).unwrap()
        );
        assert!(
            decode_peer_frame(&encode_peer_frame(&old_base).unwrap())
                .unwrap()
                .1
                .is_none()
        );
        let decoded = decode_peer_frame(&encoded).unwrap().1.unwrap();
        assert_eq!(decoded.alternates[&entity][&approved.device], alternate);
        let mut oversized = envelope.clone();
        let excess_hosts = (0..=MAX_ACCOUNT_DEVICES)
            .map(|index| {
                let host = format!("{index:064x}");
                let mut row = alternate.clone();
                row.descriptor.host_device = host.clone();
                (host, row)
            })
            .collect::<BTreeMap<_, _>>();
        oversized["folder_upload_alternates"][&entity] =
            serde_json::to_value(excess_hosts).unwrap();
        let bounded = decode_peer_frame(&serde_json::to_vec(&oversized).unwrap())
            .unwrap()
            .1
            .unwrap();
        assert!(bounded.alternates.is_empty());
        assert_eq!(bounded.uploads[&entity][&approved.device], base);
        let mut malformed = envelope;
        malformed["folder_upload_alternates"][&entity][&approved.device]["alternate_profile"]["limits"]
            ["max_chunk_bytes"] = serde_json::json!(65536);
        let decoded = decode_peer_frame(&serde_json::to_vec(&malformed).unwrap())
            .unwrap()
            .1
            .unwrap();
        assert!(decoded.alternates.is_empty());
        assert_eq!(decoded.uploads[&entity][&approved.device], base);
        let mut stale = alternate.clone();
        stale.descriptor.state = ExportState::Active;
        let empty = merge_alternates(
            None,
            &AlternateHosts::from([(approved.device.clone(), stale)]),
            dual.folder_upload_offers.get(&entity),
            Some(&stopped_hosts),
            &resource,
            &owner,
            &mut Refusals::default(),
        );
        assert!(empty.is_empty());
        assert!(
            merge_alternates(
                None,
                &AlternateHosts::from([(approved.device.clone(), alternate.clone())]),
                dual.folder_upload_offers.get(&entity),
                Some(&stopped_hosts),
                &resource,
                &"d".repeat(64),
                &mut Refusals::default()
            )
            .is_empty()
        );
        let persisted: ServiceState =
            serde_json::from_slice(&serde_json::to_vec(&dual).unwrap()).unwrap();
        assert_eq!(
            persisted.folder_upload_alternates,
            dual.folder_upload_alternates
        );
        dual.resources[0].public_key = "e".repeat(64);
        let rollback = install(&mut dual, Updates::new());
        assert!(dual.folder_upload_alternates.is_empty());
        rollback.restore(&mut dual);
        assert_eq!(
            dual.folder_upload_alternates[&entity][&approved.device],
            alternate
        );
        // Accepted deletion/recreation is scoped by the resource public key;
        // it cannot inherit the retired identity's export ID or epoch.
        let previous = state.folder_advertisements.clone();
        state.resources[0].public_key = "d".repeat(64);
        assert!(
            folder_export_descriptor(
                &state,
                &approved.resource,
                &state.resources[0].public_key,
                &approved.device
            )
            .unwrap()
            .is_none()
        );
        let rollback = install(&mut state, Updates::new());
        assert!(rollback.changed());
        assert!(state.folder_advertisements.is_empty());
        assert!(state.folder_upload_offers.is_empty());
        rollback.restore(&mut state);
        assert_eq!(state.folder_advertisements, previous);
        assert_eq!(
            state
                .folder_upload_offers
                .get(&entity)
                .and_then(|rows| rows.get(&approved.device)),
            Some(&offer)
        );
    }

    #[tokio::test]
    async fn original_export_metadata_publish_withdraw_and_failed_save_preserve_state() {
        let temporary = tempfile::tempdir().unwrap();
        let service = CenteralService::open(temporary.path().to_path_buf()).unwrap();
        let outcome: Result<ApprovedExport> = async {
            const APP: &str = "owned.folder.advertisement";
            require(!matches!(service.handle(APP, Request::RegisterApp(AppRegistration {
                display_name: "Owned folder publisher".into(), protocols: vec![PROTOCOL.into()],
            })).await, Response::Error { .. }), "registration failed")?;
            let Response::Resource(resource) = service.handle(APP, Request::RegisterResource(ResourceRegistration {
                id: "folder".into(), display_name: "Owned folder".into(), kind: ResourceKind::KeyValue, metadata: full_metadata(),
            })).await else { return Err("resource registration failed".into()); };
            let Response::Group(group) = service.handle(APP, Request::CreateGroup { name: "Owned publication group".into() }).await
                else { return Err("group creation failed".into()); };
            require(!matches!(service.handle(APP, Request::ShareResource { group_id: group.id.clone(), resource_id: resource.key.resource_id.clone() }).await,
                Response::Error { .. }), "resource sharing failed")?;
            let approved = {
                let state = service.state.lock().await;
                ApprovedExport { id: "owned-export".into(), revision: 1, account: state.local_public_key.clone(), device: state.current_device_id.clone(),
                    app: APP.into(), resource: resource.key.clone(), public_key: resource.public_key.clone(), root_identity: "test-reviewed-root".into() }
            };
            let peer = decode_public_key(&approved.device)?;
            service.peer_accounts.write().unwrap().insert(peer, approved.account.clone());
            let entity = resource_entity_id(&resource.key);
            let reviewed = super::super::folder_read_audience::capture(&*service.state.lock().await, &approved);
            require(reviewed.groups.iter().any(|row| row.id == group.id && row.resources.contains(&resource.key)), "review omitted actual group scope")?;
            let original_groups = {
                let mut state = service.state.lock().await;
                let original = state.groups.clone();
                state.groups.iter_mut().find(|row| row.id == group.id).ok_or("group missing")?.members.push(
                    GroupMember { public_key: "c".repeat(64), role: GroupRole::Spectator });
                original
            };
            require(service.approve_folder_export_reviewed(approved.clone(),
                |state| super::super::folder_read_audience::confirm(state, &approved, &reviewed)).await.is_err(),
                "stale reviewed audience approved new root")?;
            require(service.recover_folder_export(&approved).await.is_err(), "failed audience review committed an approval")?;
            service.state.lock().await.groups = original_groups;
            service.approve_folder_export_reviewed(approved.clone(),
                |state| super::super::folder_read_audience::confirm(state, &approved, &reviewed)).await?;
            service.publish_folder_export(&approved, false).await?;
            require(service.state.lock().await.folder_advertisements.is_empty(), "never-published cleanup allocated ordering")?;
            let base_before = {
                let state = service.state.lock().await;
                (state.resources.clone(), state.account_state_revision.clone(), state.account_entity_revisions.resources.clone(), resource_state_fingerprint(&state))
            };
            let publication_stop = watch::channel(false).0;
            let original_groups = {
                let mut state = service.state.lock().await;
                let original = state.groups.clone();
                state.groups.iter_mut().find(|row| row.id == group.id).ok_or("group missing")?.members.push(
                    GroupMember { public_key: "c".repeat(64), role: GroupRole::Spectator });
                original
            };
            require(service.publish_reviewed_folder_export(&approved, &reviewed, &publication_stop).await.is_err(),
                "publication ignored a post-approval audience change")?;
            service.state.lock().await.groups = original_groups;
            publication_stop.send_replace(true);
            require(service.publish_reviewed_folder_export(&approved, &reviewed, &publication_stop).await.is_err(),
                "stopped lease published an active advertisement")?;
            require(service.state.lock().await.folder_advertisements.is_empty(), "rejected publication changed ordering")?;
            let active_publication = watch::channel(false).0;
            service.publish_reviewed_folder_export(&approved, &reviewed, &active_publication).await?;
            {
                let state = service.state.lock().await;
                require((state.resources.clone(), state.account_state_revision.clone(), state.account_entity_revisions.resources.clone(), resource_state_fingerprint(&state)) == base_before,
                    "advertisement changed full-capacity base resource or revision")?;
            }
            match service.handle(APP, Request::ListFolderExports).await {
                Response::FolderExports(entries) => require(entries.len() == 1 && entries[0].resource == resource && entries[0].descriptor == descriptor(&approved, true), "wrong typed catalog")?,
                _ => return Err("typed catalog failed".into()),
            }
            require(matches!(service.handle("unregistered.catalog", Request::ListFolderExports).await, Response::Error { .. }), "unregistered catalog disclosed entries")?;
            require(matches!(service.handle(APP, Request::ListFolderUploadOffers { supported_max_chunk_bytes: None, include_large_chunks: None }).await,
                Response::FolderUploadOffers(entries) if entries.is_empty()), "readonly approval published an upload offer")?;
            require(matches!(service.handle("unregistered.catalog", Request::ListFolderUploadOffers { supported_max_chunk_bytes: None, include_large_chunks: None }).await,
                Response::Error { .. }), "unregistered caller obtained upload offers")?;
            // A mixed catalog is filtered before serialization, never projected
            // into an unsupported caller's old profile or allowed to hide old entries.
            let old_offer = UploadAdvertisement { descriptor: descriptor(&approved, true), profile: UploadProfile::streaming() };
            let mut next_descriptor = old_offer.descriptor.clone(); next_descriptor.host_device = "d".repeat(64);
            let new_offer = UploadAdvertisement { descriptor: next_descriptor.clone(),
                profile: UploadProfile::streaming_with_chunk_bytes(centeral_sdk::live_folder_upload::STREAM_CHUNK_BYTES).unwrap() };
            let alternate = UploadAlternate { descriptor: new_offer.descriptor.clone(), base_profile: new_offer.profile,
                alternate_profile: UploadProfile::large_chunks() };
            let (saved_folders, saved_offers, saved_alternates) = {
                let mut state = service.state.lock().await;
                let saved = (state.folder_advertisements.clone(), state.folder_upload_offers.clone(), state.folder_upload_alternates.clone());
                state.folder_advertisements.entry(entity.clone()).or_default().insert(next_descriptor.host_device.clone(), next_descriptor);
                state.folder_upload_offers.insert(entity.clone(), UploadHosts::from([
                    (approved.device.clone(), old_offer.clone()), (new_offer.descriptor.host_device.clone(), new_offer.clone())]));
                state.folder_upload_alternates.insert(entity.clone(), AlternateHosts::from([(new_offer.descriptor.host_device.clone(), alternate)]));
                saved
            };
            let old_rows = service.handle(APP, Request::ListFolderUploadOffers { supported_max_chunk_bytes: None, include_large_chunks: None }).await;
            let new_rows = service.handle(APP, Request::ListFolderUploadOffers { supported_max_chunk_bytes: Some(centeral_sdk::live_folder_upload::STREAM_CHUNK_BYTES), include_large_chunks: None }).await;
            let alternate_rows = service.handle(APP, Request::ListFolderUploadOffers {
                supported_max_chunk_bytes: Some(centeral_sdk::live_folder_upload::STREAM_CHUNK_BYTES), include_large_chunks: Some(true) }).await;
            let invalid_extension = service.handle(APP, Request::ListFolderUploadOffers {
                supported_max_chunk_bytes: None, include_large_chunks: Some(true) }).await;
            let denied_rows = service.handle("unregistered.catalog", Request::ListFolderUploadOffers { supported_max_chunk_bytes: Some(centeral_sdk::live_folder_upload::STREAM_CHUNK_BYTES), include_large_chunks: None }).await;
            let invalid_rows = service.handle(APP, Request::ListFolderUploadOffers { supported_max_chunk_bytes: Some(0), include_large_chunks: None }).await;
            {
                let mut state = service.state.lock().await;
                state.folder_advertisements = saved_folders; state.folder_upload_offers = saved_offers;
                state.folder_upload_alternates = saved_alternates;
            }
            require(matches!(old_rows, Response::FolderUploadOffers(entries) if entries.len() == 1
                && entries[0].resource == resource && entries[0].descriptor == old_offer.descriptor && entries[0].profile == old_offer.profile),
                "default catalog hid or changed the valid old offer")?;
            require(matches!(new_rows, Response::FolderUploadOffers(entries) if entries.len() == 2
                && entries.iter().all(|entry| entry.resource == resource)
                && entries.iter().any(|entry| entry.descriptor == old_offer.descriptor && entry.profile == old_offer.profile)
                && entries.iter().any(|entry| entry.descriptor == new_offer.descriptor && entry.profile == new_offer.profile)),
                "explicit supported catalog changed exact profiles or lost mixed entries")?;
            require(matches!(alternate_rows, Response::FolderUploadOffers(entries) if entries.len() == 2
                && entries.iter().any(|entry| entry.descriptor == old_offer.descriptor && entry.profile == old_offer.profile)
                && entries.iter().any(|entry| entry.descriptor == new_offer.descriptor && entry.profile == UploadProfile::large_chunks())),
                "optional alternate lost exact8KiB fallback or changed base identity")?;
            require(matches!(invalid_extension, Response::Error { .. }), "alternate accepted an incompatible old ceiling")?;
            require(matches!(denied_rows, Response::Error { .. }) && matches!(invalid_rows, Response::Error { .. }),
                "query support widened authority or accepted an unsupported ceiling")?;
            let path = state_path(temporary.path());
            // Both existing group transactions must keep their rollback behavior,
            // including when a legacy relay delivers the same revision first.
            for add_member in [true, false] {
                let wire = {
                    let mut state = service.state.lock().await;
                    let revision = next_group_revision(&mut state, &group.id)?;
                    let mut next_group = state.groups.iter().find(|row| row.id == group.id).ok_or("group missing")?.clone();
                    let member = "e".repeat(64);
                    if add_member { next_group.members.push(GroupMember { public_key: member, role: GroupRole::Spectator }); }
                    else { next_group.members.retain(|entry| entry.public_key != member); }
                    let mut value: serde_json::Value = serde_json::from_slice(&CenteralService::encode_group_sync_frame(&state, &next_group)?).map_err(|error| error.to_string())?;
                    value["revision"] = serde_json::Value::String(revision);
                    let mut ad = descriptor(&approved, add_member); ad.host_device = "f".repeat(64);
                    value["folder_advertisements"][&entity][&ad.host_device] = serde_json::to_value(&ad).map_err(|error| error.to_string())?;
                    let offer = UploadAdvertisement { descriptor: ad.clone(), profile: UploadApproval::with_large_chunks().base() };
                    let alternate = UploadAlternate { descriptor: ad.clone(), base_profile: offer.profile,
                        alternate_profile: UploadProfile::large_chunks() };
                    if value.get("folder_upload_offers").is_none() { value["folder_upload_offers"] = serde_json::json!({}); }
                    if value["folder_upload_offers"].get(&entity).is_none() { value["folder_upload_offers"][&entity] = serde_json::json!({}); }
                    value["folder_upload_offers"][&entity][&ad.host_device] = serde_json::to_value(offer).map_err(|error| error.to_string())?;
                    if value.get("folder_upload_alternates").is_none() { value["folder_upload_alternates"] = serde_json::json!({}); }
                    if value["folder_upload_alternates"].get(&entity).is_none() { value["folder_upload_alternates"][&entity] = serde_json::json!({}); }
                    value["folder_upload_alternates"][&entity][&ad.host_device] = serde_json::to_value(alternate).map_err(|error| error.to_string())?;
                    serde_json::to_vec(&value).map_err(|error| error.to_string())?
                };
                let before = serde_json::to_vec(&*service.state.lock().await).map_err(|error| error.to_string())?;
                receive(&service, [0x27; 32], &wire).await?;
                require(serde_json::to_vec(&*service.state.lock().await).map_err(|error| error.to_string())? == before,
                    "unauthenticated sender changed upload offers or base control")?;
                let disk = std::fs::read(&path).map_err(|error| error.to_string())?;
                std::fs::remove_file(&path).map_err(|error| error.to_string())?;
                std::fs::create_dir(&path).map_err(|error| error.to_string())?;
                let attempted = receive(&service, peer, &wire).await;
                std::fs::remove_dir(&path).map_err(|error| error.to_string())?;
                std::fs::write(&path, &disk).map_err(|error| error.to_string())?;
                attempted?;
                require(serde_json::to_vec(&*service.state.lock().await).map_err(|error| error.to_string())? == before, "group failed-save rollback lost base, sidecar or ACL state")?;
                let legacy: PeerFrame = serde_json::from_slice(&wire).map_err(|error| error.to_string())?;
                receive(&service, peer, &encode_peer_frame(&legacy)?).await?;
                receive(&service, peer, &wire).await?;
                let state = service.state.lock().await;
                require(state.groups.iter().find(|row| row.id == group.id).ok_or("group lost")?.members.iter()
                    .any(|member| member.public_key == "e".repeat(64)) == add_member, "legacy-first group update did not change membership")?;
                let mut expected = descriptor(&approved, add_member); expected.host_device = "f".repeat(64);
                require(state.folder_advertisements.get(&entity).and_then(|hosts| hosts.get(&expected.host_device)) == Some(&expected),
                    "same-revision original hint was lost after old relay")?;
                require(state.folder_upload_offers.get(&entity).and_then(|hosts| hosts.get(&expected.host_device))
                    == Some(&UploadAdvertisement { descriptor: expected.clone(), profile: UploadApproval::with_large_chunks().base() }),
                    "same-revision upload offer was lost after old relay")?;
                require(state.folder_upload_alternates.get(&entity).and_then(|hosts| hosts.get(&expected.host_device))
                    == Some(&UploadAlternate { descriptor: expected.clone(), base_profile: UploadApproval::with_large_chunks().base(),
                        alternate_profile: UploadProfile::large_chunks() }), "authenticated alternate lost after old relay or Stop")?;
                require(state.resources.iter().find(|row| row.key == resource.key) == Some(&resource), "group hint changed base")?;
            }
            let (active_wire, stopped_wire, before) = {
                let state = service.state.lock().await;
                let active = CenteralService::encode_account_state_frame(&state)?;
                let mut stopped: serde_json::Value = serde_json::from_slice(&active).map_err(|error| error.to_string())?;
                stopped["folder_advertisements"][&entity][&approved.device] = serde_json::to_value(descriptor(&approved, false)).map_err(|error| error.to_string())?;
                (active, serde_json::to_vec(&stopped).map_err(|error| error.to_string())?, serde_json::to_vec(&*state).map_err(|error| error.to_string())?)
            };
            let disk = std::fs::read(&path).map_err(|error| error.to_string())?;
            std::fs::remove_file(&path).map_err(|error| error.to_string())?;
            std::fs::create_dir(&path).map_err(|error| error.to_string())?;
            let attempted = receive(&service, peer, &stopped_wire).await;
            std::fs::remove_dir(&path).map_err(|error| error.to_string())?;
            std::fs::write(&path, &disk).map_err(|error| error.to_string())?;
            attempted?;
            require(serde_json::to_vec(&*service.state.lock().await).map_err(|error| error.to_string())? == before, "equal-base account rollback lost sidecar")?;
            receive(&service, peer, &stopped_wire).await?;
            receive(&service, peer, &active_wire).await?;
            let legacy: PeerFrame = serde_json::from_slice(&active_wire).map_err(|error| error.to_string())?;
            receive(&service, peer, &encode_peer_frame(&legacy)?).await?;
            {
                let state = service.state.lock().await;
                require(folder_export_descriptor(&state, &approved.resource, &approved.public_key, &approved.device)? == Some(descriptor(&approved, false)), "omission or stale Active lost Stop ordering")?;
                require((state.resources.clone(), state.account_state_revision.clone(), state.account_entity_revisions.resources.clone(), resource_state_fingerprint(&state)) == base_before,
                    "full-capacity metadata or base revision changed")?;
            }
            service.stop_folder_export(APP, &approved.id, approved.revision).await?;
            service.publish_folder_export(&approved, false).await?;
            require(matches!(service.handle(APP, Request::ListFolderExports).await, Response::FolderExports(entries) if entries.is_empty()), "Stopped entries appeared as available")?;
            Ok(approved)
        }.await;
        let cleanup = service.backends.shutdown().await;
        let approved = outcome.unwrap();
        cleanup.unwrap();
        // Reopen only after the original storage owner joined. This tests durable
        // ordering, not OS root/grant validation or peer delivery.
        let restarted = CenteralService::open(temporary.path().to_path_buf()).unwrap();
        let result: Result<()> = async {
            let previous = {
                let state = restarted.state.lock().await;
                folder_export_descriptor(&state, &approved.resource, &approved.public_key, &approved.device)?.ok_or("restart lost ordering")?
            };
            require(previous.state == ExportState::Stopped, "restart lost Stopped")?;
            let mut next = approved.clone(); next.id = previous.export_id; next.revision = previous.export_revision.checked_add(1).ok_or("revision exhausted")?;
            next.root_identity = "new-test-reviewed-root".into();
            restarted.approve_folder_export(next.clone()).await?;
            restarted.publish_folder_export(&next, true).await?;
            require(matches!(restarted.handle(&next.app, Request::ListFolderExports).await,
                Response::FolderExports(entries) if entries.iter().any(|entry| entry.descriptor == descriptor(&next, true))), "restart did not use stable ID/higher epoch")?;
            restarted.stop_folder_export(&next.app, &next.id, next.revision).await?;
            // A closed owned notification gate cannot turn a committed Stop into
            // either an absent entry or a successful notification receipt.
            restarted.peer_frame_serialization_bytes.close();
            require(restarted.publish_folder_export(&next, false).await ==
                Err("Folder advertisement saved locally; notification remains pending".into()),
                "closed notification gate reported success")?;
            let state = restarted.state.lock().await;
            require(folder_export_descriptor(&state, &next.resource, &next.public_key, &next.device)? == Some(descriptor(&next, false)),
                "notification failure lost committed Stop ordering")?;
            Ok(())
        }.await;
        let cleanup = restarted.backends.shutdown().await;
        result.unwrap();
        cleanup.unwrap();
    }
}
