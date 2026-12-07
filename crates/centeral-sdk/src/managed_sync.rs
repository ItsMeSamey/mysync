//! Application requests for user-approved, Provider-managed folder synchronization.
//!
//! Requests name existing application-scoped resources, never a local path or
//! credential. Admission does not approve, attach, execute or grant access.
//! The Provider rechecks the current account, exact resource identities/metadata,
//! permissions and durable operation history before accepting an intent.

use crate::protocol::{
    ResourceAccessRecord, ResourceKind, ResourceRecord, SessionOperationId, validate_app_id,
};
use crate::sync_point::{SyncPointDescriptor, SyncPointKind};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Persist the namespace/counter and complete immutable intent before dispatch.
/// This history belongs to one local Provider, account and caller application;
/// the same account on another Provider is not deduplication continuity.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSyncOperationId {
    pub namespace: String,
    pub sequence: u64,
}

impl ManagedSyncOperationId {
    pub fn valid_namespace(value: &str) -> bool {
        SessionOperationId::valid_namespace(value)
    }

    pub fn is_valid(&self) -> bool {
        self.sequence != 0 && Self::valid_namespace(&self.namespace)
    }
}

/// A supported folder data format. Neither variant conveys authority.
///
/// CenteralSyncV1 names the existing alpha files/manifest/entries representation,
/// including when that representation uses a different application namespace.
/// SyncPointV1 additionally requires the application's matching advertised folder
/// descriptor. Configuration descriptors are not folder-engine inputs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "descriptor",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum ManagedFolderDescriptor {
    CenteralSyncV1 { set_id: String, name: String },
    SyncPointV1(SyncPointDescriptor),
}

impl ManagedFolderDescriptor {
    pub fn set_id(&self) -> &str {
        match self {
            Self::CenteralSyncV1 { set_id, .. } => set_id,
            Self::SyncPointV1(descriptor) => &descriptor.id,
        }
    }

    pub fn name(&self) -> &str {
        match self {
            Self::CenteralSyncV1 { name, .. } => name,
            Self::SyncPointV1(descriptor) => &descriptor.display_name,
        }
    }
}

/// Local attachment direction selected by the user through the trusted UI.
/// Direction does not grant resource permissions. Apps cannot choose it here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedSyncMode {
    SendReceive,
    SendOnly,
    ReceiveOnly,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSyncIntent {
    pub expected_account: String,
    pub descriptor: ManagedFolderDescriptor,
    /// Capture all three complete current records without rewriting metadata.
    pub expected_bundle: Vec<ResourceRecord>,
    /// Presentation suggestion only; it is not a filesystem path.
    pub suggested_name: String,
}

impl ManagedSyncIntent {
    /// Validate the supported immutable shape without contacting a Provider.
    /// Existing rights, current records/account and approval are separate checks.
    pub fn validate_for(&self, app_id: &str) -> Result<()> {
        if !validate_app_id(app_id) || !lower_hex(&self.expected_account, 64) {
            return Err(invalid("invalid caller application or expected account"));
        }
        let set_id = self.descriptor.set_id();
        if !lower_hex(set_id, 32)
            || !valid_name(self.descriptor.name())
            || !valid_name(&self.suggested_name)
        {
            return Err(invalid("invalid folder identifier or display name"));
        }
        if self.expected_bundle.len() != 3 {
            return Err(invalid(
                "exactly three existing folder resources are required",
            ));
        }
        let expected = [
            (format!("sync/{set_id}/files"), ResourceKind::Hyperdrive),
            (format!("sync/{set_id}/manifest"), ResourceKind::KeyValue),
            (
                format!("sync/{set_id}/entries"),
                ResourceKind::AppendOnlyLog,
            ),
        ];
        let mut seen = BTreeSet::new();
        for resource in &self.expected_bundle {
            if resource.key.app_id != app_id || !seen.insert(&resource.key.resource_id) {
                return Err(invalid(
                    "folder resources must be unique and in the caller application namespace",
                ));
            }
            if !expected
                .iter()
                .any(|(id, kind)| id == &resource.key.resource_id && kind == &resource.kind)
            {
                return Err(invalid("unsupported folder resource identifier or kind"));
            }
            if !lower_hex(&resource.public_key, 64)
                || resource
                    .metadata
                    .get("centeralsync.set_id")
                    .map(String::as_str)
                    != Some(set_id)
                || resource
                    .metadata
                    .get("centeralsync.alpha")
                    .map(String::as_str)
                    != Some("true")
            {
                return Err(invalid(
                    "folder resource identity or alpha metadata does not match",
                ));
            }
            // Older descriptors may omit the display-name entry. Preserve that
            // absence; a present value must agree, and the full record is pinned.
            if resource
                .metadata
                .get("centeralsync.name")
                .is_some_and(|name| name != self.descriptor.name())
            {
                return Err(invalid("folder resource name metadata does not match"));
            }
        }
        if let ManagedFolderDescriptor::SyncPointV1(descriptor) = &self.descriptor {
            descriptor.validate(app_id)?;
            if descriptor.kind != SyncPointKind::Folder || descriptor.schema_version != 1 {
                return Err(invalid("only version-one folder sync points are supported"));
            }
            let keys = self
                .expected_bundle
                .iter()
                .map(|record| &record.key)
                .collect::<BTreeSet<_>>();
            let declared = descriptor.resources.iter().collect::<BTreeSet<_>>();
            if keys != declared {
                return Err(invalid(
                    "sync point resources do not match the captured folder bundle",
                ));
            }
            for resource in &self.expected_bundle {
                if SyncPointDescriptor::from_resource(resource)?.as_ref() != Some(descriptor) {
                    return Err(invalid(
                        "folder resource does not advertise the exact sync point descriptor",
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Only the trusted local approval/runtime flow can approve, pause or resume.
/// A requested pause remains Pausing until actual owned work has drained. A lost
/// response retries Pausing; cancellation escalates it to Stopping, never resume.
/// Cancelling an approved/running attachment can first become Stopping; Stopped
/// is published only after the runtime drains owned work. NeedsReview is not
/// authority to continue with a changed account, descriptor, bundle or grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedSyncStatus {
    Pending,
    Approved,
    Declined,
    Cancelled,
    Pausing,
    Paused,
    Stopping,
    Stopped,
    NeedsReview,
}

impl ManagedSyncStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Declined | Self::Cancelled | Self::Stopped)
    }
}

/// Public status, intentionally excluding local paths, endpoints and tokens.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedSyncRequestRecord {
    pub app_id: String,
    pub operation_id: ManagedSyncOperationId,
    pub intent: ManagedSyncIntent,
    pub revision: u64,
    pub status: ManagedSyncStatus,
    pub attachment_id: Option<String>,
    pub selected_mode: Option<ManagedSyncMode>,
}

/// Data passed from the internal checked executor to a managed folder engine.
/// This is not a public request/response or an authority-bearing capability.
/// Public fields permit transport between crates; constructing it grants nothing.
/// The trusted executor must obtain fresh approval, identity and access checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedSyncBundle {
    pub approval: ManagedSyncRequestRecord,
    /// Fresh opaque 32-lowercase-hex ID of the live Provider runtime. Compare
    /// only; it is not a bearer, permission, persisted lease or restart proof.
    pub provider_instance: String,
    pub resources: Vec<ResourceRecord>,
    pub access: Vec<ResourceAccessRecord>,
}

fn lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn valid_name(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

fn invalid(reason: &str) -> Error {
    Error::Protocol(format!("invalid managed folder sync request: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{Request, ResourceKey, Response};
    use crate::sync_point::SYNC_POINT_METADATA_KEY;
    use std::collections::BTreeMap;

    fn operation() -> ManagedSyncOperationId {
        ManagedSyncOperationId {
            namespace: "1".repeat(32),
            sequence: 1,
        }
    }

    fn intent() -> ManagedSyncIntent {
        let id = "a".repeat(32);
        let bundle = [
            ("files", ResourceKind::Hyperdrive),
            ("manifest", ResourceKind::KeyValue),
            ("entries", ResourceKind::AppendOnlyLog),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (suffix, kind))| ResourceRecord {
            key: ResourceKey {
                app_id: "browser.example".into(),
                resource_id: format!("sync/{id}/{suffix}"),
            },
            display_name: suffix.into(),
            kind,
            public_key: format!("{index:064x}"),
            metadata: BTreeMap::from([
                ("centeralsync.set_id".into(), id.clone()),
                ("centeralsync.alpha".into(), "true".into()),
                ("application.extra".into(), "preserved".into()),
            ]),
        })
        .collect();
        ManagedSyncIntent {
            expected_account: "b".repeat(64),
            descriptor: ManagedFolderDescriptor::CenteralSyncV1 {
                set_id: id,
                name: "Extension files".into(),
            },
            expected_bundle: bundle,
            suggested_name: "Browser extensions".into(),
        }
    }

    fn descriptor_intent() -> ManagedSyncIntent {
        let mut value = intent();
        let descriptor = SyncPointDescriptor {
            id: value.descriptor.set_id().into(),
            display_name: value.descriptor.name().into(),
            kind: SyncPointKind::Folder,
            schema_version: 1,
            resources: value
                .expected_bundle
                .iter()
                .map(|record| record.key.clone())
                .collect(),
        };
        for record in &mut value.expected_bundle {
            record.metadata.insert(
                SYNC_POINT_METADATA_KEY.into(),
                serde_json::to_string(&descriptor).unwrap(),
            );
        }
        value.descriptor = ManagedFolderDescriptor::SyncPointV1(descriptor);
        value
    }

    #[test]
    fn operation_identity_is_separate_and_requires_nonzero_lower_hex_namespace() {
        assert!(operation().is_valid());
        let mut invalid = operation();
        invalid.sequence = 0;
        assert!(!invalid.is_valid());
        invalid.sequence = 1;
        invalid.namespace = "A".repeat(32);
        assert!(!invalid.is_valid());
        assert!(!ManagedSyncOperationId::valid_namespace("../a"));
        assert_eq!(
            serde_json::from_str::<ManagedSyncOperationId>(
                &serde_json::to_string(&operation()).unwrap()
            )
            .unwrap(),
            operation()
        );
    }

    #[test]
    fn legacy_bundle_preserves_optional_name_and_unrelated_metadata() {
        let mut value = intent();
        value.validate_for("browser.example").unwrap();
        let before = value.clone();
        assert_eq!(
            serde_json::from_str::<ManagedSyncIntent>(&serde_json::to_string(&value).unwrap())
                .unwrap(),
            before
        );
        assert_eq!(
            value.expected_bundle[0].metadata["application.extra"],
            "preserved"
        );
        value.expected_bundle[0]
            .metadata
            .insert("centeralsync.name".into(), "Extension files".into());
        value.validate_for("browser.example").unwrap();
        value.expected_bundle[0]
            .metadata
            .insert("centeralsync.name".into(), "Changed".into());
        assert!(value.validate_for("browser.example").is_err());
    }

    #[test]
    fn wrong_namespace_duplicate_missing_and_wrong_kind_bundles_are_rejected() {
        assert!(intent().validate_for("different.app").is_err());
        let mut value = intent();
        value.expected_bundle.pop();
        assert!(value.validate_for("browser.example").is_err());
        let mut value = intent();
        value.expected_bundle[1] = value.expected_bundle[0].clone();
        assert!(value.validate_for("browser.example").is_err());
        let mut value = intent();
        value.expected_bundle[0].kind = ResourceKind::BlobStore;
        assert!(value.validate_for("browser.example").is_err());
        let mut value = intent();
        value.expected_bundle[0]
            .metadata
            .remove("centeralsync.alpha");
        assert!(value.validate_for("browser.example").is_err());
        let mut value = intent();
        value.expected_bundle[0]
            .metadata
            .insert("centeralsync.set_id".into(), "c".repeat(32));
        assert!(value.validate_for("browser.example").is_err());
    }

    #[test]
    fn advertised_descriptor_must_match_the_supported_folder_bundle() {
        descriptor_intent().validate_for("browser.example").unwrap();
        let mut value = descriptor_intent();
        value.expected_bundle[0]
            .metadata
            .remove(SYNC_POINT_METADATA_KEY);
        assert!(value.validate_for("browser.example").is_err());
        let mut value = descriptor_intent();
        if let ManagedFolderDescriptor::SyncPointV1(descriptor) = &mut value.descriptor {
            descriptor.kind = SyncPointKind::Configuration;
        }
        assert!(value.validate_for("browser.example").is_err());
        let mut value = descriptor_intent();
        if let ManagedFolderDescriptor::SyncPointV1(descriptor) = &mut value.descriptor {
            descriptor.schema_version = 2;
        }
        assert!(value.validate_for("browser.example").is_err());
    }

    #[test]
    fn request_wire_uses_operation_id_without_discriminator_collision() {
        let request = Request::RequestManagedFolderSync {
            operation_id: operation(),
            intent: intent(),
        };
        let wire = serde_json::to_value(&request).unwrap();
        assert_eq!(wire["operation"], "request_managed_folder_sync");
        assert_eq!(wire["operation_id"]["sequence"], 1);
        assert_eq!(serde_json::from_value::<Request>(wire).unwrap(), request);
        for request in [
            Request::GetManagedFolderSync {
                operation_id: operation(),
            },
            Request::ListManagedFolderSync,
            Request::CancelManagedFolderSync {
                operation_id: operation(),
                expected_revision: 7,
            },
            Request::RetireManagedFolderSyncThrough {
                namespace: "1".repeat(32),
                through: 7,
            },
        ] {
            assert_eq!(
                serde_json::from_value::<Request>(serde_json::to_value(&request).unwrap()).unwrap(),
                request
            );
        }
    }

    #[test]
    fn record_round_trip_exposes_status_and_mode_but_rejects_local_path_field() {
        let record = ManagedSyncRequestRecord {
            app_id: "browser.example".into(),
            operation_id: operation(),
            intent: intent(),
            revision: 4,
            status: ManagedSyncStatus::Pausing,
            attachment_id: Some("opaque-attachment".into()),
            selected_mode: Some(ManagedSyncMode::ReceiveOnly),
        };
        let response = Response::ManagedFolderSync(record.clone());
        assert_eq!(
            serde_json::from_value::<Response>(serde_json::to_value(&response).unwrap()).unwrap(),
            response
        );
        let mut wire = serde_json::to_value(record).unwrap();
        assert_eq!(wire["status"], "pausing");
        assert_eq!(wire["selected_mode"], "receive_only");
        assert!(!ManagedSyncStatus::Pausing.is_terminal());
        assert!(!ManagedSyncStatus::Paused.is_terminal());
        assert_eq!(
            serde_json::to_value(ManagedSyncStatus::Paused).unwrap(),
            serde_json::json!("paused")
        );
        wire["local_path"] = serde_json::json!("/not-a-public-field");
        assert!(serde_json::from_value::<ManagedSyncRequestRecord>(wire).is_err());
        for value in [
            serde_json::Value::Null,
            serde_json::json!("active"),
            serde_json::json!(true),
        ] {
            assert!(serde_json::from_value::<ManagedSyncStatus>(value).is_err());
        }
        assert!(serde_json::from_value::<ManagedSyncMode>(serde_json::json!("invalid")).is_err());
    }
}
