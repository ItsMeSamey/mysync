//! Centeral-generated store names. Requesting applications never supply a path.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct StoreId(String);

impl StoreId {
    pub fn generate() -> Self {
        Self(format!("{:032x}", rand::random::<u128>()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for StoreId {
    type Error = String;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.len() != 32
            || !value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("Invalid managed folder store identifier".into());
        }
        Ok(Self(value))
    }
}

impl From<StoreId> for String {
    fn from(value: StoreId) -> Self {
        value.0
    }
}

/// Only the main app chooses `centeral_private_dir`. It is not read from a
/// request/descriptor or a saved application-owned engine configuration.
pub fn store_path(
    centeral_private_dir: &Path,
    account: &str,
    application: &str,
    id: &StoreId,
) -> PathBuf {
    centeral_private_dir
        .join("managed-sync")
        .join("stores")
        .join(digest(account))
        .join(digest(application))
        .join(id.as_str())
}

fn digest(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_store_never_adopts_an_application_supplied_path() {
        let id = StoreId::try_from("1".repeat(32)).unwrap();
        let root = Path::new("/owned/centeral");
        let hostile_name = "../../native-sync/config.json";
        let path = store_path(root, hostile_name, "/outside/app", &id);
        assert!(path.starts_with(root.join("managed-sync/stores")));
        assert_eq!(path.strip_prefix(root).unwrap().components().count(), 5);
        assert!(!path.to_string_lossy().contains("native-sync"));
        assert_ne!(path, store_path(root, hostile_name, "other-app", &id));
        assert_ne!(path, store_path(root, "other-account", "/outside/app", &id));
        assert_ne!(path, root.join("centeralsync"));
    }

    #[test]
    fn persisted_store_identifier_rejects_path_and_noncanonical_forms() {
        for id in [
            "../outside",
            "",
            "ABCDEFABCDEFABCDEFABCDEFABCDEFABCD",
            "00000000000000000000000000000000/child",
        ] {
            assert!(StoreId::try_from(id.to_string()).is_err());
            assert!(serde_json::from_str::<StoreId>(&format!("{id:?}")).is_err());
        }
        let id = StoreId::try_from("a".repeat(32)).unwrap();
        assert_eq!(
            serde_json::from_str::<StoreId>(&serde_json::to_string(&id).unwrap()).unwrap(),
            id
        );
    }
}
