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

pub fn delete_account() -> Result<(), String> {
    store().delete().map(|_| ()).map_err(|e| e.to_string())
}

pub fn public_key_hex(keypair: &KeyPair) -> String {
    hex::encode(keypair.public_key)
}
