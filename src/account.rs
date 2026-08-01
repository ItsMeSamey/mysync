//! GUI adapter around the reusable account provider.

use centeral_core::AccountStore;
use peeroxide::KeyPair;
use std::path::PathBuf;

fn account_path() -> PathBuf {
    directories::BaseDirs::new()
        .map(|dirs| dirs.config_dir().join("centeral").join("account.json"))
        .unwrap_or_else(|| PathBuf::from("./account.json"))
}

fn store() -> AccountStore {
    AccountStore::new(account_path())
}

pub fn create_account() -> Result<KeyPair, String> {
    store()
        .create()
        .map(|identity| identity.keypair())
        .map_err(|e| e.to_string())
}

pub fn load_keypair() -> Option<KeyPair> {
    store().load().ok().map(|identity| identity.keypair())
}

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

pub fn export_seed_hex() -> Result<String, String> {
    let keypair = store().load().map_err(|error| error.to_string())?.keypair();
    Ok(hex::encode(&keypair.secret_key[..32]))
}

/// Removes only this device's persisted account credential. Provider data is
/// retained so signing back in with the same account restores local state.
pub fn logout() -> Result<(), String> {
    store()
        .delete()
        .map(|_| ())
        .map_err(|error| error.to_string())
}
