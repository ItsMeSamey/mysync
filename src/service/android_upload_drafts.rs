//! Durable original Android upload-only draft metadata reservation. No root
//! grant, read export, generic resource creation or caller-selected key.
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
use super::android_upload_platform_review::ConsumedTarget;
use super::*;
use centeral_sdk::{app_unregister::AppRegistrationBinding, live_folder_upload::UploadProfile};

const APP: &str = "centeral.shared-folders";
const PREFIX: &str = "account-only-v1:android-upload:";
const MYFM_PACKAGE: &str = "app.itsmesamey.myfm";
const MYFM_SIGNER: &str = "3866bc43d3dd58bc0cfa9c716a93aaa6f34abdfaa7315a3b924079397d1decfe";
pub(super) const MAX_DRAFTS: usize = centeral_sdk::live_folder::MAX_EXPORTS;
type Result<T> = std::result::Result<T, String>;
fn refused() -> String {
    "Original Android upload draft unavailable".into()
}
fn hex(v: &str, n: usize) -> bool {
    v.len() == n
        && v.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
pub(super) fn reserved_resource(app: &str, id: &str) -> bool {
    app == APP && id.starts_with(PREFIX)
}
pub(super) fn reserved_entity(id: &str) -> bool {
    resource_entity_parts(id).is_some_and(|(app, resource)| reserved_resource(app, resource))
}
pub(super) fn blocks_generic_data(app: &str, request: &Request) -> bool {
    if app != APP {
        return false;
    }
    if native_folder_sessions::data_resource(request)
        .is_some_and(|(id, _)| reserved_resource(app, id))
    {
        return true;
    }
    match request {
        Request::SealAppData { resource_id, .. }
        | Request::OpenAppData { resource_id, .. }
        | Request::ShareResource { resource_id, .. }
        | Request::UnshareResource { resource_id, .. }
        | Request::ShareResourceIfCurrent { resource_id, .. }
        | Request::UnshareResourceIfCurrent { resource_id, .. } => {
            reserved_resource(app, resource_id)
        }
        Request::ShareResourcesIfCurrent { resources, .. }
        | Request::UnshareResourcesIfCurrent { resources, .. } => resources
            .iter()
            .any(|r| reserved_resource(app, &r.resource_id)),
        _ => false,
    }
}
fn draft_resource(draft: &str) -> ResourceKey {
    ResourceKey {
        app_id: APP.into(),
        resource_id: format!("{PREFIX}{draft}"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DraftPhase {
    Pending,
    ResourceCreated,
    ColdRetired,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DraftRecord {
    pub(super) draft: String,
    pub(super) account: String,
    pub(super) device: String,
    pub(super) peer_device: String,
    pub(super) peer_generation: u64,
    pub(super) peer_added_at: u64,
    pub(super) pairing_epoch: String,
    pub(super) profile: UploadProfile,
    pub(super) registration: AppRegistrationBinding,
    pub(super) resource: ResourceKey,
    pub(super) export: String,
    pub(super) revision: u64,
    pub(super) public_key: Option<String>,
    pub(super) service_instance: String,
    pub(super) android_generation: String,
    pub(super) account_generation: u64,
    pub(super) fgs_nonce: String,
    pub(super) package: String,
    pub(super) uid: u32,
    pub(super) signer: String,
    pub(super) install_epoch: String,
    pub(super) phase: DraftPhase,
}
impl DraftRecord {
    pub(super) fn valid(&self) -> bool {
        [
            self.draft.as_str(),
            &self.account,
            &self.device,
            &self.peer_device,
            &self.android_generation,
            &self.fgs_nonce,
            &self.install_epoch,
        ]
        .into_iter()
        .all(|v| hex(v, 64))
            && self.device != self.peer_device
            && hex(&self.service_instance, 32)
            && self.account_generation > 0
            && self.uid > 0
            && self.peer_generation > 0
            && super::valid_pairing_generation(&self.pairing_epoch)
            && self.package == MYFM_PACKAGE
            && self.signer == MYFM_SIGNER
            && self.registration.validate_for(APP).is_ok()
            && self.registration.account_public_key == self.account
            && self.registration.provider_instance == self.service_instance
            && self.registration.app.id == APP
            && self
                .registration
                .app
                .protocols
                .iter()
                .any(|p| p == centeral_sdk::live_folder_upload::PROTOCOL)
            && self.resource == draft_resource(&self.draft)
            && hex(&self.export, 32)
            && self.revision == 1
            && matches!(self.profile, UploadProfile::StreamV2 { .. })
            && self.profile.validate().is_ok()
            && self.public_key.as_ref().is_none_or(|v| hex(v, 64))
            && match self.phase {
                DraftPhase::Pending => self.public_key.is_none(),
                DraftPhase::ResourceCreated => self.public_key.is_some(),
                DraftPhase::ColdRetired => true,
            }
    }
    pub(super) fn blocks_session(
        &self,
        state: &ServiceState,
        app: &str,
        row: &SessionRecord,
    ) -> bool {
        app == APP
            && row.owner_app == APP
            && self.account == state.local_public_key
            && self.device == state.current_device_id
            && matches!(
                row.protocol.as_str(),
                centeral_sdk::live_folder_upload::PROTOCOL | centeral_sdk::live_folder::PROTOCOL
            )
            && row.metadata.get("centeral.live_folder.export_id") == Some(&self.export)
            && row
                .metadata
                .get("centeral.live_folder.export_revision")
                .is_some_and(|v| v == &self.revision.to_string())
    }
}

/// One native ownership receipt from actual resource backend creation and
/// atomic persisted resource+draft record. No Clone, Deserialize or public
/// constructor. Folder publication must recheck exact current state+owner.
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
pub(super) struct NativeDraftReceipt {
    pub(super) record: DraftRecord,
    pub(super) target: ConsumedTarget,
}
#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
impl NativeDraftReceipt {
    pub(super) fn owner_resource_current(
        &self,
        service: &CenteralService,
        state: &ServiceState,
    ) -> bool {
        self.target.owner_current(service, state)
            && self.target.selected_peer_current(state)
            && self.record.phase == DraftPhase::ResourceCreated
            && state.android_upload_reservations.draft(&self.record.draft) == Some(&self.record)
            && service
                .app_registration_binding(state, APP)
                .ok()
                .flatten()
                .as_ref()
                == Some(&self.record.registration)
            && !state
                .pending_resource_deletions
                .contains(&self.record.resource)
            && !state
                .resource_owners
                .contains_key(&resource_entity_id(&self.record.resource))
            && !state
                .resources
                .iter()
                .any(|r| r.key == self.record.resource)
            && self
                .record
                .public_key
                .as_ref()
                .is_some_and(|key| hex(key, 64))
    }
    pub(super) fn current(&self, service: &CenteralService, state: &ServiceState) -> bool {
        self.owner_resource_current(service, state) && self.target.current(service, state)
    }
}

/// Private single-entered registration permit. Core common resource create
/// path consumes it, verifies again before commit and atomically stores receipt.
pub(super) struct DraftRegistrationPermit {
    pending: DraftRecord,
    #[cfg(all(
        feature = "mesh-core",
        any(target_os = "android", all(test, target_os = "linux"))
    ))]
    target: ConsumedTarget,
}
impl DraftRegistrationPermit {
    #[cfg(all(
        feature = "mesh-core",
        any(target_os = "android", all(test, target_os = "linux"))
    ))]
    pub(super) fn matches(
        &self,
        service: &CenteralService,
        state: &ServiceState,
        key: &ResourceKey,
    ) -> bool {
        self.target.current(service, state)
            && &self.pending.resource == key
            && self.pending.phase == DraftPhase::Pending
            && state.android_upload_reservations.draft(&self.pending.draft) == Some(&self.pending)
            && service
                .app_registration_binding(state, APP)
                .ok()
                .flatten()
                .as_ref()
                == Some(&self.pending.registration)
    }
    #[cfg(not(all(
        feature = "mesh-core",
        any(target_os = "android", all(test, target_os = "linux"))
    )))]
    pub(super) fn matches(
        &self,
        _service: &CenteralService,
        _state: &ServiceState,
        _key: &ResourceKey,
    ) -> bool {
        // No platform review constructor exists in this feature graph.
        false
    }
    #[cfg(all(
        feature = "mesh-core",
        any(target_os = "android", all(test, target_os = "linux"))
    ))]
    pub(super) fn admission_guard(&self) -> Result<std::sync::MutexGuard<'_, ()>> {
        self.target.admission_guard()
    }
    #[cfg(not(all(
        feature = "mesh-core",
        any(target_os = "android", all(test, target_os = "linux"))
    )))]
    pub(super) fn admission_guard(&self) -> Result<std::sync::MutexGuard<'_, ()>> {
        Err(refused())
    }
    pub(super) fn commit_resource(
        &self,
        state: &mut ServiceState,
        resource: &ResourceRecord,
    ) -> Result<DraftRecord> {
        let pending = state
            .android_upload_reservations
            .draft_mut(&self.pending.draft)
            .ok_or_else(refused)?;
        if pending != &self.pending
            || resource.key != self.pending.resource
            || resource.kind != ResourceKind::KeyValue
            || !hex(&resource.public_key, 64)
        {
            return Err(refused());
        }
        let previous = pending.clone();
        pending.public_key = Some(resource.public_key.clone());
        pending.phase = DraftPhase::ResourceCreated;
        Ok(previous)
    }
    pub(super) fn rollback_resource(&self, state: &mut ServiceState, previous: DraftRecord) {
        if let Some(row) = state
            .android_upload_reservations
            .draft_mut(&self.pending.draft)
        {
            *row = previous;
        }
    }
}

#[cfg(all(
    feature = "mesh-core",
    any(target_os = "android", all(test, target_os = "linux"))
))]
impl CenteralService {
    pub(super) async fn reserve_android_upload_draft(
        &self,
        target: ConsumedTarget,
    ) -> Result<NativeDraftReceipt> {
        let resource = draft_resource(&target.draft);
        let pending = {
            let mut state = self.state.lock().await;
            let _admission = target.admission_guard()?;
            if !target.current(self, &state)
                || state
                    .android_upload_reservations
                    .draft(&target.draft)
                    .is_some()
                || state.android_upload_reservations.draft_count() >= MAX_DRAFTS
                || state.resources.iter().any(|r| r.key == resource)
                || state.pending_resource_deletions.contains(&resource)
            {
                return Err(refused());
            }
            let registration = self
                .app_registration_binding(&state, APP)
                .ok()
                .flatten()
                .ok_or_else(refused)?;
            let owner = &target.owner;
            let candidate = DraftRecord {
                draft: target.draft.clone(),
                account: owner.local_account.clone(),
                device: owner.local_device.clone(),
                peer_device: hex::encode(target.peer),
                peer_generation: target.peer_generation,
                peer_added_at: target.peer_added_at,
                pairing_epoch: target.pairing_epoch.clone(),
                profile: target.profile,
                registration,
                resource: resource.clone(),
                export: new_id(),
                revision: 1,
                public_key: None,
                service_instance: owner.native_instance.clone(),
                android_generation: owner.android_generation.clone(),
                account_generation: owner.account_generation,
                fgs_nonce: owner.fgs_nonce.clone(),
                package: MYFM_PACKAGE.into(),
                uid: owner.myfm_uid,
                signer: MYFM_SIGNER.into(),
                install_epoch: owner.myfm_install_epoch.clone(),
                phase: DraftPhase::Pending,
            };
            if !candidate.valid() {
                return Err(refused());
            }
            state
                .android_upload_reservations
                .insert_draft(candidate.clone())?;
            if self.persist(&state).is_err() {
                // A failed persistence acknowledgement may be ambiguous.
                // Keep the original marker in memory, never create/retry.
                return Err(refused());
            }
            // Actual durable pending V4 marker exists before backend create.
            candidate
        };
        let permit = DraftRegistrationPermit { pending, target };
        let registration = centeral_sdk::protocol::ResourceRegistration {
            id: resource.resource_id.clone(),
            display_name: "Upload destination".into(),
            kind: ResourceKind::KeyValue,
            metadata: BTreeMap::from([(
                ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),
                ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into(),
            )]),
        };
        let response = self
            .register_resource_with_draft(APP, registration, Some(&permit))
            .await;
        let Response::Resource(actual) = response else {
            return Err(refused());
        };
        let state = self.state.lock().await;
        let record = state
            .android_upload_reservations
            .draft(&permit.pending.draft)
            .cloned()
            .ok_or_else(refused)?;
        if record.resource != actual.key || record.public_key.as_ref() != Some(&actual.public_key) {
            return Err(refused());
        }
        let receipt = NativeDraftReceipt {
            record,
            target: permit.target,
        };
        if !receipt.current(self, &state) {
            return Err(refused());
        }
        Ok(receipt)
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    #[test]
    fn exact_reserved_metadata_scope_denies_generic_data_without_touching_other_resources() {
        let id = format!("{PREFIX}{}", "a".repeat(64));
        let put = Request::KvPut {
            resource_id: id.clone(),
            key: "owned".into(),
            value: vec![1],
        };
        assert!(reserved_resource(APP, &id));
        assert!(blocks_generic_data(APP, &put));
        assert!(!blocks_generic_data("unrelated.app", &put));
        let ordinary = Request::KvPut {
            resource_id: "account-only-v1:ordinary".into(),
            key: "owned".into(),
            value: vec![1],
        };
        assert!(!blocks_generic_data(APP, &ordinary));
        assert!(blocks_generic_data(
            APP,
            &Request::SealAppData {
                resource_id: id.clone(),
                value: vec![1]
            }
        ));
        assert!(blocks_generic_data(
            APP,
            &Request::ShareResource {
                group_id: "owned".into(),
                resource_id: id.clone()
            }
        ));
        let record = ResourceRecord {
            key: ResourceKey {
                app_id: APP.into(),
                resource_id: id,
            },
            display_name: "Owned metadata".into(),
            kind: ResourceKind::KeyValue,
            public_key: "b".repeat(64),
            metadata: BTreeMap::from([(
                ACCOUNT_ONLY_RESOURCE_SCOPE_KEY.into(),
                ACCOUNT_ONLY_RESOURCE_SCOPE_V1.into(),
            )]),
        };
        assert!(!valid_resource_record_shape(&record));
        assert!(reserved_entity(&resource_entity_id(&record.key)));
        let mut ordinary = record.clone();
        ordinary.key.resource_id = "account-only-v1:ordinary".into();
        assert!(valid_resource_record_shape(&ordinary));
        assert!(!reserved_entity(&resource_entity_id(&ordinary.key)));
        let mut unrelated = record;
        unrelated.key.app_id = "unrelated.app".into();
        assert!(valid_resource_record_shape(&unrelated));
        assert!(!reserved_entity(&resource_entity_id(&unrelated.key)));
    }
}
