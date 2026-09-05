//! GUI adapter around the reusable account provider.

#[cfg(feature = "local-account")]
use centeral_core::AccountStore;
use peeroxide::KeyPair;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[cfg(feature = "local-account")]
fn account_path() -> PathBuf {
    directories::BaseDirs::new()
        .map(|dirs| dirs.config_dir().join("centeral").join("account.json"))
        .unwrap_or_else(|| PathBuf::from("./account.json"))
}

#[cfg(feature = "local-account")]
fn store() -> AccountStore {
    AccountStore::new(account_path())
}

#[cfg(feature = "local-account")]
pub fn create_account() -> Result<KeyPair, String> {
    store()
        .create()
        .map(|identity| identity.keypair())
        .map_err(|e| e.to_string())
}

#[cfg(feature = "local-account")]
pub fn load_keypair() -> Result<Option<KeyPair>, String> {
    let store = store();
    if !store.exists() {
        return Ok(None);
    }
    store
        .load()
        .map(|identity| Some(identity.keypair()))
        .map_err(|error| error.to_string())
}

#[cfg(feature = "local-account")]
pub fn restore_from_seed_hex(value: &str) -> Result<KeyPair, String> {
    let bytes = hex::decode(value).map_err(|error| format!("secret seed must be hex: {error}"))?;
    let seed: [u8; 32] = bytes
        .try_into()
        .map_err(|_| "secret seed must contain exactly 32 bytes".to_string())?;
    store()
        .import_seed(seed)
        .map(|identity| identity.keypair())
        .map_err(|error| error.to_string())
}

pub fn public_key_hex(keypair: &KeyPair) -> String {
    hex::encode(keypair.public_key)
}

#[cfg(feature = "local-account")]
pub fn export_seed_hex() -> Result<String, String> {
    let keypair = store().load().map_err(|error| error.to_string())?.keypair();
    Ok(hex::encode(&keypair.secret_key[..32]))
}

/// Removes only this device's persisted account credential. Provider data is
/// retained so signing back in with the same account restores local state.
#[cfg(feature = "local-account")]
pub fn logout() -> Result<(), String> {
    store()
        .delete()
        .map(|_| ())
        .map_err(|error| error.to_string())
}

const MAX_DEVICE_SEED_FILE_BYTES: u64 = 256;

fn device_seed_path(base: &Path) -> PathBuf {
    base.join("device-seed")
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
fn sync_created_directory_entries(missing: &[PathBuf]) -> Result<(), String> {
    for directory in missing.iter().rev() {
        let parent = directory
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::File::open(parent)
            .and_then(|parent| parent.sync_all())
            .map_err(|error| format!("sync device data parent directory: {error}"))?;
    }
    Ok(())
}

pub fn store_device_identity(base: &Path, seed: [u8; 32]) -> Result<(), String> {
    #[cfg(unix)]
    let missing_directories = missing_directory_chain(base);
    std::fs::create_dir_all(base).map_err(|error| format!("create device data: {error}"))?;
    #[cfg(unix)]
    sync_created_directory_entries(&missing_directories)?;
    let path = device_seed_path(base);
    if path.exists() {
        return Err(format!(
            "device identity already exists: {}",
            path.display()
        ));
    }
    let temporary = base.join(format!(
        ".device-seed-{}-{:032x}.tmp",
        std::process::id(),
        rand::random::<u128>()
    ));
    let mut temporary_created = false;
    let write_result = (|| -> Result<(), String> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temporary)
            .map_err(|error| format!("create device identity: {error}"))?;
        temporary_created = true;
        file.write_all(hex::encode(seed).as_bytes())
            .map_err(|error| format!("write device identity: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("sync device identity: {error}"))?;
        drop(file);
        // hard_link gives us an atomic no-clobber commit. rename() would
        // replace an existing secret on Unix.
        std::fs::hard_link(&temporary, &path)
            .map_err(|error| format!("commit device identity: {error}"))?;
        // The hard link is the commit point. Cleanup/fsync failures after this
        // must not make callers treat a committed identity as absent.
        let _ = std::fs::remove_file(&temporary);
        #[cfg(unix)]
        let _ = std::fs::File::open(base).and_then(|directory| directory.sync_all());
        Ok(())
    })();
    if write_result.is_err() && temporary_created {
        let _ = std::fs::remove_file(&temporary);
    }
    write_result
}

pub fn ensure_device_identity(base: &Path) -> Result<(), String> {
    let path = device_seed_path(base);
    if path.exists() {
        if !path.is_file() {
            return Err(format!(
                "device identity path is not a file: {}",
                path.display()
            ));
        }
        load_device_identity(base)?;
        return Ok(());
    }
    let seed: [u8; 32] = rand::random();
    match store_device_identity(base, seed) {
        Ok(()) => Ok(()),
        Err(_error) if path.exists() => {
            load_device_identity(base)?;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

pub fn load_device_identity(base: &Path) -> Result<KeyPair, String> {
    let path = device_seed_path(base);
    let file = std::fs::File::open(&path)
        .map_err(|error| format!("failed to read device identity {}: {error}", path.display()))?;
    if file
        .metadata()
        .map_err(|error| {
            format!(
                "failed to inspect device identity {}: {error}",
                path.display()
            )
        })?
        .len()
        > MAX_DEVICE_SEED_FILE_BYTES
    {
        return Err(format!(
            "invalid device identity {}: file is too large",
            path.display()
        ));
    }
    let mut value = String::new();
    file.take(MAX_DEVICE_SEED_FILE_BYTES + 1)
        .read_to_string(&mut value)
        .map_err(|error| format!("failed to read device identity {}: {error}", path.display()))?;
    if value.len() as u64 > MAX_DEVICE_SEED_FILE_BYTES {
        return Err(format!(
            "invalid device identity {}: file is too large",
            path.display()
        ));
    }
    let bytes = hex::decode(value.trim())
        .map_err(|error| format!("invalid device identity {}: {error}", path.display()))?;
    let seed: [u8; 32] = bytes.try_into().map_err(|_| {
        format!(
            "invalid device identity {}: seed must be exactly 32 bytes",
            path.display()
        )
    })?;
    Ok(KeyPair::from_seed(seed))
}
