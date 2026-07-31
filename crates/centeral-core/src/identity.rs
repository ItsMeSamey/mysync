use crate::{Error, Result};
use peeroxide::KeyPair;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

const ACCOUNT_VERSION: u16 = 1;

#[derive(Debug, Serialize, Deserialize)]
struct AccountFile {
    #[serde(default = "account_version")]
    version: u16,
    seed: String,
}

const fn account_version() -> u16 {
    ACCOUNT_VERSION
}

/// A HyperDHT identity. Its public key is the stable account identifier.
#[derive(Clone)]
pub struct Identity {
    keypair: KeyPair,
}

impl Identity {
    pub fn generate() -> Self {
        let mut seed = [0; 32];
        rand::rngs::OsRng.fill_bytes(&mut seed);
        Self::from_seed(seed)
    }

    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self {
            keypair: KeyPair::from_seed(seed),
        }
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.keypair.public_key
    }

    pub fn public_key_hex(&self) -> String {
        hex::encode(self.public_key())
    }

    pub fn keypair(&self) -> KeyPair {
        self.keypair.clone()
    }

    pub(crate) fn secret_key(&self) -> &[u8; 64] {
        &self.keypair.secret_key
    }

    fn seed(&self) -> [u8; 32] {
        self.keypair.secret_key[..32]
            .try_into()
            .expect("a HyperDHT secret key always contains a 32-byte seed")
    }
}

/// Explicit, testable account persistence location.
#[derive(Clone, Debug)]
pub struct AccountStore {
    path: PathBuf,
}

impl AccountStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn exists(&self) -> bool {
        self.path.is_file()
    }

    pub fn create(&self) -> Result<Identity> {
        let identity = Identity::generate();
        self.save_new(&identity)?;
        Ok(identity)
    }

    pub fn import_seed(&self, seed: [u8; 32]) -> Result<Identity> {
        let identity = Identity::from_seed(seed);
        self.save_new(&identity)?;
        Ok(identity)
    }

    pub fn load(&self) -> Result<Identity> {
        let bytes = std::fs::read(&self.path).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => Error::AccountMissing(self.path.clone()),
            _ => Error::Io(error),
        })?;
        let account: AccountFile = serde_json::from_slice(&bytes)?;
        if account.version != ACCOUNT_VERSION {
            return Err(Error::InvalidAccount(format!(
                "unsupported version {}",
                account.version
            )));
        }
        let decoded =
            hex::decode(account.seed).map_err(|e| Error::InvalidAccount(e.to_string()))?;
        let seed: [u8; 32] = decoded
            .try_into()
            .map_err(|_| Error::InvalidAccount("seed must be exactly 32 bytes".into()))?;
        Ok(Identity::from_seed(seed))
    }

    pub fn delete(&self) -> Result<bool> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn save_new(&self, identity: &Identity) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let data = serde_json::to_vec_pretty(&AccountFile {
            version: ACCOUNT_VERSION,
            seed: hex::encode(identity.seed()),
        })?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&self.path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                Error::AccountExists(self.path.clone())
            } else {
                Error::Io(error)
            }
        })?;
        file.write_all(&data)?;
        file.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_round_trip_and_refuses_overwrite() {
        let temp = tempfile::tempdir().unwrap();
        let store = AccountStore::new(temp.path().join("account.json"));
        let identity = store.create().unwrap();
        assert_eq!(store.load().unwrap().public_key(), identity.public_key());
        assert!(matches!(store.create(), Err(Error::AccountExists(_))));
    }

    #[test]
    fn deterministic_seed_matches_after_import() {
        let temp = tempfile::tempdir().unwrap();
        let seed = [7; 32];
        let identity = AccountStore::new(temp.path().join("a.json"))
            .import_seed(seed)
            .unwrap();
        assert_eq!(
            identity.public_key(),
            Identity::from_seed(seed).public_key()
        );
    }

    #[test]
    fn delete_is_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let store = AccountStore::new(temp.path().join("account.json"));
        store.create().unwrap();
        assert!(store.delete().unwrap());
        assert!(!store.delete().unwrap());
    }

    #[test]
    fn malformed_seed_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("account.json");
        std::fs::write(&path, br#"{"version":1,"seed":"00"}"#).unwrap();
        assert!(matches!(
            AccountStore::new(path).load(),
            Err(Error::InvalidAccount(_))
        ));
    }
}
