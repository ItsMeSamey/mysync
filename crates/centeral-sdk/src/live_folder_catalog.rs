//! Strict routing advertisements, never filesystem or access authority.
use crate::app_unregister::AppRegistrationBinding;
use crate::live_folder;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};

pub const METADATA_PREFIX: &str = "centeral.live_folder.v1.";
pub const MAX_ADVERTISEMENT_BYTES: usize = 2048;
fn invalid() -> Error {
    Error::Protocol("invalid live folder advertisement".into())
}
fn hex32(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportState {
    Active,
    Stopped,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportDescriptor {
    pub version: u16,
    pub export_id: String,
    pub export_revision: u64,
    pub protocol: String,
    pub host_account: String,
    pub host_device: String,
    pub resource_public_key: String,
    pub root: String,
    pub state: ExportState,
}
impl ExportDescriptor {
    pub fn validate(&self) -> Result<()> {
        live_folder::validate_id(&self.export_id)?;
        if self.version != 1
            || self.export_revision == 0
            || self.protocol != live_folder::PROTOCOL
            || self.root != live_folder::ROOT_HANDLE
            || !AppRegistrationBinding::valid_account(&self.host_account)
            || !hex32(&self.host_device)
            || !hex32(&self.resource_public_key)
        {
            return Err(invalid());
        }
        Ok(())
    }
    pub fn metadata_key(&self) -> Result<String> {
        self.validate()?;
        Ok(format!("{METADATA_PREFIX}{}", self.host_device))
    }
    pub fn encode(&self) -> Result<String> {
        self.validate()?;
        let encoded = serde_json::to_string(self)?;
        if encoded.len() > MAX_ADVERTISEMENT_BYTES {
            return Err(invalid());
        }
        Ok(encoded)
    }
    pub fn parse(key: &str, value: &str) -> Result<Self> {
        if value.len() > MAX_ADVERTISEMENT_BYTES {
            return Err(invalid());
        }
        let descriptor: Self = serde_json::from_str(value).map_err(|_| invalid())?;
        if descriptor.metadata_key()? != key {
            return Err(invalid());
        }
        Ok(descriptor)
    }
}
/// A read-authorized discovery row from the original Provider. It is not a
/// filesystem capability or a promise that a later session/read is authorized.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderCatalogEntry {
    pub resource: crate::protocol::ResourceRecord,
    pub descriptor: ExportDescriptor,
}
impl FolderCatalogEntry {
    pub fn validate(&self) -> Result<()> {
        self.descriptor.validate()?;
        if !crate::protocol::validate_app_id(&self.resource.key.app_id)
            || !crate::protocol::validate_resource_id(&self.resource.key.resource_id)
            || self.resource.public_key != self.descriptor.resource_public_key
        {
            return Err(invalid());
        }
        Ok(())
    }
}
/// Identity-only original selected read export. No resource metadata, paths,
/// ACL assertion or reconstructed review. Native independently checks the exact
/// current catalog and resource reader access with the retained session guard.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadSelection {
    pub resource: crate::protocol::ResourceKey,
    pub public_key: String,
    pub descriptor: ExportDescriptor,
}
impl ReadSelection {
    pub fn from_entry(entry: &FolderCatalogEntry) -> Result<Self> {
        entry.validate()?;
        let selected = Self {resource:entry.resource.key.clone(),public_key:entry.resource.public_key.clone(),descriptor:entry.descriptor.clone()};
        selected.validate()?;
        Ok(selected)
    }
    pub fn validate(&self) -> Result<()> {
        self.descriptor.validate()?;
        if self.descriptor.state != ExportState::Active
            || self.public_key != self.descriptor.resource_public_key
            || !crate::protocol::validate_app_id(&self.resource.app_id)
            || !crate::protocol::validate_resource_id(&self.resource.resource_id) {
            return Err(invalid());
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn descriptor() -> ExportDescriptor {
        ExportDescriptor {
            version: 1,
            export_id: "export1".into(),
            export_revision: 2,
            protocol: live_folder::PROTOCOL.into(),
            host_account: "a".repeat(64),
            host_device: "b".repeat(64),
            resource_public_key: "c".repeat(64),
            root: "root".into(),
            state: ExportState::Active,
        }
    }
    #[test]
    fn advertisement_is_strict_and_bound_to_exact_device_key() {
        let value = descriptor();
        let key = value.metadata_key().unwrap();
        assert_eq!(
            ExportDescriptor::parse(&key, &value.encode().unwrap()).unwrap(),
            value
        );
        assert!(
            ExportDescriptor::parse(
                &format!("{METADATA_PREFIX}{}", "d".repeat(64)),
                &value.encode().unwrap()
            )
            .is_err()
        );
        let mut unknown = serde_json::to_value(&value).unwrap();
        unknown["path"] = "/private/root".into();
        assert!(ExportDescriptor::parse(&key, &unknown.to_string()).is_err());
        let mut stopped = value.clone();
        stopped.state = ExportState::Stopped;
        assert_eq!(
            ExportDescriptor::parse(&key, &stopped.encode().unwrap())
                .unwrap()
                .state,
            ExportState::Stopped
        );
        let mut missing = serde_json::to_value(&value).unwrap();
        missing.as_object_mut().unwrap().remove("state");
        assert!(ExportDescriptor::parse(&key, &missing.to_string()).is_err());
        let mut wrong_account = value.clone();
        wrong_account.host_account = "a".repeat(128);
        assert!(wrong_account.encode().is_err());
        let mut entry = FolderCatalogEntry {
            resource: crate::protocol::ResourceRecord {
                key: crate::protocol::ResourceKey {
                    app_id: "centeral.shared-folders".into(),
                    resource_id: "folder1".into(),
                },
                display_name: "Folder".into(),
                kind: crate::protocol::ResourceKind::Hyperdrive,
                public_key: value.resource_public_key.clone(),
                metadata: Default::default(),
            },
            descriptor: value.clone(),
        };
        entry.validate().unwrap();
        entry.resource.public_key = "d".repeat(64);
        assert!(entry.validate().is_err());
        entry.resource.public_key = value.resource_public_key.clone();
        entry.resource.key.resource_id.clear();
        assert!(entry.validate().is_err());
        let mut wrong = value;
        wrong.root = "../../root".into();
        assert!(wrong.encode().is_err());
    }
}
