//! Discoverable application sync points over ordinary namespaced resources.
//!
//! Descriptors are presentation metadata, not permissions. Registering a sync
//! point does not share its resources or authorize another application. Existing
//! resource ownership and group grants remain authoritative.
//!
//! Configuration resources currently use a convergent, per-key last-writer-wins
//! map. Concurrent writes to different keys survive independently; concurrent
//! writes to the same key resolve by revision ordering. This is not a multi-key
//! transaction or a promise that every concurrent application intent is retained.

use crate::protocol::{
    ResourceKey, ResourceRecord, ResourceRegistration, validate_app_id, validate_resource_id,
};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Reserved resource metadata entry containing a version-one descriptor.
pub const SYNC_POINT_METADATA_KEY: &str = "centeral.sync_point.v1";

const MAX_ASSOCIATED_RESOURCES: usize = 16;
const MAX_DESCRIPTOR_BYTES: usize = 4 * 1024;
const MAX_DISPLAY_NAME_BYTES: usize = 256;
const MAX_METADATA_ENTRIES: usize = 128;
const MAX_METADATA_KEY_BYTES: usize = 256;
const MAX_METADATA_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncPointKind {
    /// A folder attachment whose files may need conflict recovery.
    Folder,
    /// Application settings backed by a convergent data resource.
    Configuration,
}

/// One application-defined sync point, possibly backed by several resources.
///
/// IDs are opaque and never interpreted as local filesystem paths. The schema
/// version belongs to the application data model; the metadata key versions the
/// descriptor format independently.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncPointDescriptor {
    pub id: String,
    pub display_name: String,
    pub kind: SyncPointKind,
    pub schema_version: u32,
    pub resources: Vec<ResourceKey>,
}

impl SyncPointDescriptor {
    /// Check namespacing and shape without making a Provider request.
    ///
    /// This does not establish that associated resources exist or are shared.
    pub fn validate(&self, owner_app: &str) -> Result<()> {
        if !validate_app_id(owner_app) || !validate_resource_id(&self.id) {
            return Err(invalid(
                "invalid owner application or sync point identifier",
            ));
        }
        if self.display_name.trim().is_empty()
            || self.display_name.len() > MAX_DISPLAY_NAME_BYTES
            || self.display_name.chars().any(char::is_control)
        {
            return Err(invalid("invalid display name"));
        }
        if self.schema_version == 0 {
            return Err(invalid("schema version must be nonzero"));
        }
        if self.resources.is_empty() || self.resources.len() > MAX_ASSOCIATED_RESOURCES {
            return Err(invalid("a sync point needs between 1 and 16 resources"));
        }
        let mut unique = BTreeSet::new();
        for resource in &self.resources {
            if resource.app_id != owner_app || !validate_resource_id(&resource.resource_id) {
                return Err(invalid(
                    "associated resources must belong to the owner application",
                ));
            }
            if !unique.insert(resource) {
                return Err(invalid("duplicate associated resource"));
            }
        }
        Ok(())
    }

    /// Attach metadata before initially registering an associated resource.
    ///
    /// Only the reserved descriptor entry is replaced. Other application
    /// metadata is preserved, and validation failure leaves the registration
    /// unchanged. Register each associated resource through the normal SDK API;
    /// attaching this descriptor creates neither a folder attachment nor a grant.
    /// Re-registering an existing resource does not update its metadata. Inspect
    /// the returned resource record rather than assuming this descriptor was saved.
    pub fn attach_to_registration(
        &self,
        owner_app: &str,
        registration: &mut ResourceRegistration,
    ) -> Result<()> {
        self.validate(owner_app)?;
        if !self
            .resources
            .iter()
            .any(|resource| resource.app_id == owner_app && resource.resource_id == registration.id)
        {
            return Err(invalid("registration is not an associated resource"));
        }
        let encoded = serde_json::to_string(self)?;
        if !metadata_with_descriptor_fits(&registration.metadata, &encoded) {
            return Err(invalid(
                "descriptor and existing metadata exceed the resource metadata limits",
            ));
        }
        registration
            .metadata
            .insert(SYNC_POINT_METADATA_KEY.into(), encoded);
        Ok(())
    }

    /// Read a descriptor from a Provider resource, if the resource advertises one.
    ///
    /// A malformed known descriptor is an error rather than an ordinary resource.
    /// Unrelated metadata is ignored. Callers should group matching descriptors
    /// by `(resource.key.app_id, descriptor.id)`, never by the descriptor ID alone.
    pub fn from_resource(resource: &ResourceRecord) -> Result<Option<Self>> {
        let Some(encoded) = resource.metadata.get(SYNC_POINT_METADATA_KEY) else {
            return Ok(None);
        };
        if encoded.len() > MAX_DESCRIPTOR_BYTES {
            return Err(invalid(
                "descriptor exceeds the resource metadata value limit",
            ));
        }
        let descriptor: Self = serde_json::from_str(encoded)
            .map_err(|_| invalid("malformed version-one descriptor"))?;
        descriptor.validate(&resource.key.app_id)?;
        if !descriptor.resources.contains(&resource.key) {
            return Err(invalid(
                "advertising resource is not associated with this sync point",
            ));
        }
        Ok(Some(descriptor))
    }
}

fn metadata_with_descriptor_fits(metadata: &BTreeMap<String, String>, descriptor: &str) -> bool {
    let additional_entry = usize::from(!metadata.contains_key(SYNC_POINT_METADATA_KEY));
    if metadata.len().saturating_add(additional_entry) > MAX_METADATA_ENTRIES {
        return false;
    }
    let mut total = 0usize;
    for (key, value) in metadata
        .iter()
        .filter(|(key, _)| key.as_str() != SYNC_POINT_METADATA_KEY)
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .chain(std::iter::once((SYNC_POINT_METADATA_KEY, descriptor)))
    {
        if key.len() > MAX_METADATA_KEY_BYTES || value.len() > MAX_DESCRIPTOR_BYTES {
            return false;
        }
        let Some(next) = total
            .checked_add(key.len())
            .and_then(|total| total.checked_add(value.len()))
        else {
            return false;
        };
        total = next;
        if total > MAX_METADATA_BYTES {
            return false;
        }
    }
    true
}

fn invalid(message: &str) -> Error {
    Error::Protocol(format!("invalid sync point: {message}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ResourceKind;
    use std::collections::BTreeMap;

    fn descriptor() -> SyncPointDescriptor {
        SyncPointDescriptor {
            id: "extension settings/main".into(),
            display_name: "Extension settings".into(),
            kind: SyncPointKind::Configuration,
            schema_version: 1,
            resources: vec![ResourceKey {
                app_id: "browser app".into(),
                resource_id: "../../opaque-settings-id".into(),
            }],
        }
    }

    fn registration() -> ResourceRegistration {
        ResourceRegistration {
            id: "../../opaque-settings-id".into(),
            display_name: "Settings data".into(),
            kind: ResourceKind::KeyValue,
            metadata: BTreeMap::from([("application.schema".into(), "extension-v3".into())]),
        }
    }

    fn record(registration: ResourceRegistration) -> ResourceRecord {
        ResourceRecord {
            key: ResourceKey {
                app_id: "browser app".into(),
                resource_id: registration.id,
            },
            display_name: registration.display_name,
            kind: registration.kind,
            public_key: "not-used-by-descriptor".into(),
            metadata: registration.metadata,
        }
    }

    #[test]
    fn descriptor_round_trip_preserves_application_metadata_and_opaque_ids() {
        let descriptor = descriptor();
        let mut registration = registration();
        descriptor
            .attach_to_registration("browser app", &mut registration)
            .unwrap();
        assert_eq!(registration.metadata["application.schema"], "extension-v3");
        assert_eq!(
            SyncPointDescriptor::from_resource(&record(registration)).unwrap(),
            Some(descriptor)
        );
    }

    #[test]
    fn foreign_or_duplicate_associations_do_not_mutate_registration() {
        let original = registration();
        let mut registration = original.clone();
        let mut descriptor = descriptor();
        descriptor.resources[0].app_id = "another app".into();
        assert!(
            descriptor
                .attach_to_registration("browser app", &mut registration)
                .is_err()
        );
        assert_eq!(registration, original);
        descriptor.resources[0].app_id = "browser app".into();
        descriptor.resources.push(descriptor.resources[0].clone());
        assert!(
            descriptor
                .attach_to_registration("browser app", &mut registration)
                .is_err()
        );
        assert_eq!(registration, original);
    }

    #[test]
    fn unrelated_metadata_is_not_a_descriptor_but_malformed_metadata_is_an_error() {
        let mut resource = record(registration());
        assert_eq!(SyncPointDescriptor::from_resource(&resource).unwrap(), None);
        resource
            .metadata
            .insert(SYNC_POINT_METADATA_KEY.into(), "{broken".into());
        assert!(SyncPointDescriptor::from_resource(&resource).is_err());
        resource.metadata.insert(
            SYNC_POINT_METADATA_KEY.into(),
            "x".repeat(MAX_DESCRIPTOR_BYTES + 1),
        );
        assert!(SyncPointDescriptor::from_resource(&resource).is_err());
    }

    #[test]
    fn descriptor_cannot_advertise_from_an_unassociated_resource() {
        let mut registration = registration();
        descriptor()
            .attach_to_registration("browser app", &mut registration)
            .unwrap();
        let mut resource = record(registration);
        resource.key.resource_id = "unrelated".into();
        assert!(SyncPointDescriptor::from_resource(&resource).is_err());
        resource.key.resource_id = "../../opaque-settings-id".into();
        resource.key.app_id = "another app".into();
        assert!(SyncPointDescriptor::from_resource(&resource).is_err());
    }

    #[test]
    fn encoded_size_is_bounded_before_metadata_is_replaced() {
        let mut descriptor = descriptor();
        for index in 0..8 {
            descriptor.resources.push(ResourceKey {
                app_id: "browser app".into(),
                resource_id: format!("{index}{}", "x".repeat(900)),
            });
        }
        let original = registration();
        let mut registration = original.clone();
        assert!(
            descriptor
                .attach_to_registration("browser app", &mut registration)
                .is_err()
        );
        assert_eq!(registration, original);
    }

    #[test]
    fn schema_and_visible_name_are_required() {
        let mut descriptor = descriptor();
        descriptor.schema_version = 0;
        assert!(descriptor.validate("browser app").is_err());
        descriptor.schema_version = 1;
        descriptor.display_name = " \n ".into();
        assert!(descriptor.validate("browser app").is_err());
    }

    #[test]
    fn combined_metadata_limits_are_checked_without_partial_mutation() {
        for metadata in [
            (0..MAX_METADATA_ENTRIES)
                .map(|index| (format!("field-{index}"), "value".into()))
                .collect(),
            (0..16)
                .map(|index| (format!("{index:02}"), "x".repeat(4090)))
                .collect(),
        ] {
            let mut registration = registration();
            registration.metadata = metadata;
            let before = registration.clone();
            assert!(
                descriptor()
                    .attach_to_registration("browser app", &mut registration)
                    .is_err()
            );
            assert_eq!(registration, before);
        }
    }
}
