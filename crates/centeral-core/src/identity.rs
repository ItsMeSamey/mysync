use crate::{Error, Result};
use peeroxide::KeyPair;
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Serialize, Deserialize)]
struct AccountFile {
    seed: String,
}

const MAX_ACCOUNT_FILE_BYTES: u64 = 4 * 1024;

/// A HyperDHT identity. Its public key is the stable account identifier.
#[derive(Clone)]
pub struct Identity {
    keypair: KeyPair,
}

impl Identity {
    pub fn generate() -> Self {
        let mut seed = [0; 32];
        rand::rng().fill_bytes(&mut seed);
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
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&self.keypair.secret_key[..32]);
        seed
    }
}

/// Explicit, testable account persistence location.
#[derive(Clone, Debug)]
pub struct AccountStore {
    path: PathBuf,
}

#[cfg(unix)]
fn missing_directory_chain(path: &Path) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    let mut current = path;
    while !current.exists() {
        missing.push(current.to_path_buf());
        let Some(parent) = current.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        current = parent;
    }
    missing
}

#[cfg(unix)]
fn sync_created_directory_entries(missing: &[PathBuf]) -> std::io::Result<()> {
    for directory in missing.iter().rev() {
        let parent = directory
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

/// Commit an already-synced staging file without replacing any directory entry.
fn publish_new_account(staging: &Path, destination: &Path) -> std::io::Result<()> {
    #[cfg(any(target_os = "android", target_os = "linux"))]
    {
        // Android app policy permits renaming private files but denies hard links.
        // NOREPLACE retains the atomic no-clobber guarantee, including symlinks.
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            staging,
            rustix::fs::CWD,
            destination,
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(std::io::Error::from)
    }
    #[cfg(not(any(target_os = "android", target_os = "linux")))]
    {
        std::fs::hard_link(staging, destination)
    }
}

impl AccountStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Publish an already-synced private staging file without replacing a name.
    /// The caller owns staging permissions, data validation, and directory syncing.
    /// This reuses account publication's Android/Linux NOREPLACE behavior.
    pub fn publish_synced_file(staging: &Path, destination: &Path) -> std::io::Result<()> {
        publish_new_account(staging, destination)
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
        let file = std::fs::File::open(&self.path).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => Error::AccountMissing(self.path.clone()),
            _ => Error::Io(error),
        })?;
        let metadata = file.metadata()?;
        if metadata.len() > MAX_ACCOUNT_FILE_BYTES {
            return Err(Error::InvalidAccount("account file is too large".into()));
        }
        let capacity = usize::try_from(metadata.len())
            .map_err(|_| Error::InvalidAccount("account file is too large".into()))?;
        let mut bytes = Vec::with_capacity(capacity);
        file.take(MAX_ACCOUNT_FILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_ACCOUNT_FILE_BYTES {
            return Err(Error::InvalidAccount("account file is too large".into()));
        }
        // Private record values must not enter Display or Debug diagnostics.
        let account: AccountFile = serde_json::from_slice(&bytes).map_err(|_| {
            Error::InvalidAccount("account file is malformed; original file retained".into())
        })?;
        let decoded =
            hex::decode(account.seed).map_err(|e| Error::InvalidAccount(e.to_string()))?;
        let seed: [u8; 32] = decoded
            .try_into()
            .map_err(|_| Error::InvalidAccount("seed must be exactly 32 bytes".into()))?;
        Ok(Identity::from_seed(seed))
    }

    pub fn delete(&self) -> Result<bool> {
        match std::fs::remove_file(&self.path) {
            Ok(()) => {
                #[cfg(unix)]
                if let Some(parent) = self
                    .path
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                {
                    // remove_file() is the commit point. A directory fsync
                    // failure can reduce crash durability, but returning an
                    // error here would tell callers the credential still
                    // exists after it has already been removed.
                    let _ = std::fs::File::open(parent).and_then(|directory| directory.sync_all());
                }
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn save_new(&self, identity: &Identity) -> Result<()> {
        let parent = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        #[cfg(unix)]
        let missing_directories = missing_directory_chain(parent);
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        sync_created_directory_entries(&missing_directories)?;
        if self.path.exists() {
            return Err(Error::AccountExists(self.path.clone()));
        }
        let data = serde_json::to_vec_pretty(&AccountFile {
            seed: hex::encode(identity.seed()),
        })?;
        let file_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("account.json");
        let temporary = parent.join(format!(
            ".{file_name}-{}-{:032x}.tmp",
            std::process::id(),
            rand::random::<u128>()
        ));
        let mut temporary_created = false;
        let result = (|| -> Result<()> {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temporary)?;
            temporary_created = true;
            file.write_all(&data)?;
            file.sync_all()?;
            drop(file);
            publish_new_account(&temporary, &self.path).map_err(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    Error::AccountExists(self.path.clone())
                } else {
                    Error::Io(error)
                }
            })?;
            // Publication committed the identity. Staging cleanup and directory
            // fsync are post-commit durability work, not transaction failure.
            let _ = std::fs::remove_file(&temporary);
            #[cfg(unix)]
            let _ = std::fs::File::open(parent).and_then(|directory| directory.sync_all());
            Ok(())
        })();
        if result.is_err() && temporary_created {
            let _ = std::fs::remove_file(&temporary);
        }
        result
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
    fn account_publication_preserves_an_existing_destination_and_staging() {
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("account.json");
        let staging = temp.path().join("staging.json");
        std::fs::write(&destination, b"existing account").unwrap();
        std::fs::write(&staging, b"new account").unwrap();

        let error = publish_new_account(&staging, &destination).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&destination).unwrap(), b"existing account");
        assert_eq!(std::fs::read(&staging).unwrap(), b"new account");
    }

    #[cfg(unix)]
    #[test]
    fn account_import_does_not_replace_a_dangling_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("account.json");
        let link_target = Path::new("missing-account.json");
        std::os::unix::fs::symlink(link_target, &destination).unwrap();
        let store = AccountStore::new(destination.clone());

        assert!(!destination.exists());
        assert!(matches!(
            store.import_seed([9; 32]),
            Err(Error::AccountExists(_))
        ));
        assert_eq!(std::fs::read_link(&destination).unwrap(), link_target);
        assert!(!temp.path().join(link_target).exists());
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn concurrent_account_publication_has_one_complete_winner() {
        const WRITERS: usize = 8;
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("account.json");
        let staged: Vec<_> = (0..WRITERS)
            .map(|index| {
                let identity = Identity::from_seed([index as u8; 32]);
                let path = temp.path().join(format!("staging-{index}.json"));
                let bytes = serde_json::to_vec(&AccountFile {
                    seed: hex::encode(identity.seed()),
                })
                .unwrap();
                let mut file = std::fs::File::create(&path).unwrap();
                file.write_all(&bytes).unwrap();
                file.sync_all().unwrap();
                (path, bytes, identity.public_key())
            })
            .collect();
        let barrier = std::sync::Barrier::new(WRITERS);
        let results = std::thread::scope(|scope| {
            let barrier = &barrier;
            let destination = &destination;
            let workers: Vec<_> = staged
                .iter()
                .map(|(path, _, _)| {
                    scope.spawn(move || {
                        barrier.wait();
                        publish_new_account(path, destination)
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        let winners: Vec<_> = results
            .iter()
            .enumerate()
            .filter_map(|(index, result)| result.is_ok().then_some(index))
            .collect();
        assert_eq!(winners.len(), 1);
        for result in results.iter().filter(|result| result.is_err()) {
            assert_eq!(
                result.as_ref().unwrap_err().kind(),
                std::io::ErrorKind::AlreadyExists
            );
        }
        let (_, bytes, public_key) = &staged[winners[0]];
        assert_eq!(std::fs::read(&destination).unwrap(), *bytes);
        assert_eq!(
            AccountStore::new(destination).load().unwrap().public_key(),
            *public_key
        );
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
    fn relative_account_path_is_supported() {
        let path = PathBuf::from(format!(
            ".centeral-account-test-{:032x}.json",
            rand::random::<u128>()
        ));
        let store = AccountStore::new(path.clone());
        let result = store.create();
        let _ = std::fs::remove_file(&path);
        assert!(result.is_ok());
    }

    #[test]
    fn oversized_account_file_is_rejected_before_decode() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("account.json");
        std::fs::write(&path, vec![b'x'; MAX_ACCOUNT_FILE_BYTES as usize + 1]).unwrap();
        assert!(matches!(
            AccountStore::new(path).load(),
            Err(Error::InvalidAccount(message)) if message == "account file is too large"
        ));
    }

    #[test]
    fn malformed_account_json_redacts_values_and_preserves_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("account.json");
        let store = AccountStore::new(path.clone());
        assert!(matches!(store.load(), Err(Error::AccountMissing(_))));
        let marker = "benign-account-parser-marker";
        let bytes = serde_json::to_vec(marker).unwrap();
        std::fs::write(&path, &bytes).unwrap();

        let Err(error) = store.load() else {
            panic!("wrong-shaped account must fail");
        };

        assert!(matches!(&error, Error::InvalidAccount(message)
            if message == "account file is malformed; original file retained"));
        assert_eq!(
            error.to_string(),
            "invalid account: account file is malformed; original file retained"
        );
        assert!(!format!("{error:?}").contains(marker));
        assert!(std::error::Error::source(&error).is_none());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn malformed_seed_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("account.json");
        std::fs::write(&path, br#"{"seed":"00"}"#).unwrap();
        assert!(matches!(
            AccountStore::new(path).load(),
            Err(Error::InvalidAccount(_))
        ));
    }
}
