//! Exact-snapshot local KV mutation. Unknown outcomes must never be retried automatically.
use crate::app_unregister::AppRegistrationBinding;
use crate::protocol::{ResourceKind, ResourceRecord, validate_resource_id};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};

pub const MAX_KEY_BYTES: usize = 4096;
pub const MAX_VALUE_BYTES: usize = 3 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KvMutationTarget {
    pub registration: AppRegistrationBinding,
    pub resource: ResourceRecord,
}
impl KvMutationTarget {
    pub fn validate_for(&self, app: &str) -> Result<()> {
        self.registration.validate_for(app)?;
        let resource = &self.resource;
        let metadata_bytes = resource
            .metadata
            .iter()
            .try_fold(0usize, |total, (key, value)| {
                total.checked_add(key.len())?.checked_add(value.len())
            });
        if resource.key.app_id != app
            || !validate_resource_id(&resource.key.resource_id)
            || resource.kind != ResourceKind::KeyValue
            || resource.display_name.trim().is_empty()
            || resource.display_name.len() > 256
            || !lower_hex(&resource.public_key, 64)
            || resource.metadata.len() > 128
            || resource
                .metadata
                .iter()
                .any(|(key, value)| key.len() > 256 || value.len() > 4096)
            || metadata_bytes.is_none_or(|bytes| bytes > 64 * 1024)
        {
            return Err(Error::Protocol("Invalid conditional KV target".into()));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub enum KvMutation {
    Put { key: String, value: Vec<u8> },
    Delete { key: String },
}
impl KvMutation {
    pub fn validate(&self) -> Result<()> {
        let key = match self {
            Self::Put { key, .. } | Self::Delete { key } => key,
        };
        if key.is_empty()
            || key.len() > MAX_KEY_BYTES
            || matches!(self, Self::Put { value, .. } if value.len() > MAX_VALUE_BYTES)
        {
            return Err(Error::Protocol(
                "Conditional KV mutation exceeds existing key/value bounds".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum KvMutationRejection {
    Invalid,
    BindingChanged,
    ResourceChanged,
    PermissionDenied,
    StorageUnavailable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", deny_unknown_fields)]
pub enum KvMutationOutcome {
    /// The original local backend acknowledged this append; not a peer acknowledgement.
    Applied { mutation_id: String },
    /// The Provider did not dispatch a backend append for this request.
    Rejected { reason: KvMutationRejection },
    /// The append or reply may have completed. Do not automatically retry or refresh the target.
    Unknown,
}
impl KvMutationOutcome {
    pub(crate) fn valid_reply(&self) -> bool {
        match self {
            Self::Applied { mutation_id } => lower_hex(mutation_id, 160),
            Self::Rejected { .. } | Self::Unknown => true,
        }
    }
}
fn lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::protocol::{AppRecord, ResourceKey};
    use std::collections::BTreeMap;

    pub(crate) fn target() -> KvMutationTarget {
        KvMutationTarget {
            registration: AppRegistrationBinding {
                account_public_key: "a".repeat(64),
                provider_instance: "b".repeat(32),
                registration_revision: "revision-one".into(),
                app: AppRecord {
                    id: "conditional.settings".into(),
                    display_name: "Settings".into(),
                    protocols: Vec::new(),
                },
            },
            resource: ResourceRecord {
                key: ResourceKey {
                    app_id: "conditional.settings".into(),
                    resource_id: "settings".into(),
                },
                display_name: "Settings".into(),
                kind: ResourceKind::KeyValue,
                public_key: "c".repeat(64),
                metadata: BTreeMap::new(),
            },
        }
    }
    #[test]
    fn conditional_kv_is_bounded_and_carries_full_snapshots() {
        let original = target();
        original.validate_for("conditional.settings").unwrap();
        assert!(original.validate_for("other.app").is_err());
        let mut changed = original.clone();
        changed
            .resource
            .metadata
            .insert("purpose".into(), "different".into());
        assert_ne!(original, changed);
        let encoded = serde_json::to_vec(&original).unwrap();
        assert_eq!(
            serde_json::from_slice::<KvMutationTarget>(&encoded).unwrap(),
            original
        );
        for mutation in [
            KvMutation::Put {
                key: "theme".into(),
                value: b"dark".to_vec(),
            },
            KvMutation::Delete {
                key: "theme".into(),
            },
        ] {
            mutation.validate().unwrap();
            assert_eq!(
                serde_json::from_slice::<KvMutation>(&serde_json::to_vec(&mutation).unwrap())
                    .unwrap(),
                mutation
            );
        }
        assert!(
            KvMutation::Delete { key: String::new() }
                .validate()
                .is_err()
        );
        assert!(
            KvMutation::Put {
                key: "x".into(),
                value: vec![0; MAX_VALUE_BYTES + 1]
            }
            .validate()
            .is_err()
        );
        assert!(
            !KvMutationOutcome::Applied {
                mutation_id: "not-an-id".into()
            }
            .valid_reply()
        );
        assert!(KvMutationOutcome::Unknown.valid_reply());
    }
}

/// Validate one complete, bounded response independently of provider framing.
pub(crate) fn validate_full_snapshot(snapshot: &crate::ValueRange) -> crate::Result<()> {
    use sha2::{Digest, Sha256};
    let valid = match (&snapshot.value, &snapshot.content_hash) {
        (None, None) => snapshot.total_size == 0,
        (Some(value), Some(hash)) if value.len() <= MAX_VALUE_BYTES &&
            snapshot.total_size == value.len() as u64 => {
            let local: String = Sha256::digest(value).iter()
                .map(|byte| format!("{byte:02x}")).collect();
            &local == hash
        }
        _ => false,
    };
    if valid { Ok(()) } else {
        Err(crate::Error::Protocol("Invalid full conditional KV snapshot".into()))
    }
}

#[cfg(test)]
mod full_snapshot_tests {
    use super::*;
    #[test]
    fn full_snapshot_rejects_partial_hash_size_and_noncanonical_absence() {
        let absent = crate::ValueRange { value: None, content_hash: None, total_size: 0 };
        assert!(validate_full_snapshot(&absent).is_ok());
        let mut bad = absent.clone();bad.total_size=1;
        assert!(validate_full_snapshot(&bad).is_err());
        let bytes=b"abc".to_vec();
        let value = crate::ValueRange {
            value:Some(bytes), content_hash:Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into()),
            total_size:3,
        };
        assert!(validate_full_snapshot(&value).is_ok());
        let mut bad=value.clone();bad.value.as_mut().unwrap().pop();
        assert!(validate_full_snapshot(&bad).is_err());
        let mut bad=value.clone();bad.content_hash=Some("0".repeat(64));
        assert!(validate_full_snapshot(&bad).is_err());
        let mut bad=value.clone();bad.content_hash=bad.content_hash.map(|s|s.to_uppercase());
        assert!(validate_full_snapshot(&bad).is_err());
        let mut bad=value;bad.value=Some(vec![0;MAX_VALUE_BYTES+1]);bad.total_size=(MAX_VALUE_BYTES+1) as u64;
        assert!(validate_full_snapshot(&bad).is_err());
    }

    #[test]
    fn full_snapshot_maximum_wire_and_empty_value_are_distinct_from_absence() {
        use sha2::{Digest,Sha256};
        let bytes=vec![255;MAX_VALUE_BYTES];
        let hash:String=Sha256::digest(&bytes).iter().map(|byte|format!("{byte:02x}")).collect();
        let full=crate::ValueRange {total_size:bytes.len() as u64,value:Some(bytes),content_hash:Some(hash)};
        assert!(validate_full_snapshot(&full).is_ok());
        let wire=serde_json::to_vec(&crate::protocol::Response::ValueRange(full)).unwrap();
        assert!(wire.len()<crate::framing::MAX_MESSAGE);
        let empty=crate::ValueRange {total_size:0,value:Some(Vec::new()),
            content_hash:Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into())};
        assert!(validate_full_snapshot(&empty).is_ok());
        assert_ne!(empty,crate::ValueRange{value:None,content_hash:None,total_size:0});
    }
}
