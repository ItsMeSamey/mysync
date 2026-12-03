//! An offline intent with no config row is normally a recoverable, unpublished creation.
//! Only an explicit detach that witnessed both records may retire it after the row disappears.
use super::{OfflineIntent, Store, load_for, save_for, stale, state_existing};
use crate::{
    Config, Error, Result, SyncEngine, application_scope, is_hex, storage, validate_config,
    validate_id,
};
use cap_fs_ext::MetadataExt;
use cap_std::fs::Dir;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{BufWriter, Read, Write};

const FILE: &str = "offline-detach.json";
// Room for the escaped application ID and fixed-size fields. Legacy stores can
// have arbitrary device ID strings, so bound their escaped length separately.
const MARKER_OVERHEAD: usize = 8192;

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Detach {
    version: u32,
    app_id: String,
    device_id: String,
    set_id: String,
    nonce: String,
    intent_hash: String,
}

fn intent_hash(intent: &OfflineIntent) -> Result<String> {
    let mut hash = Sha256::new();
    let mut writer = BufWriter::new(&mut hash);
    serde_json::to_writer(&mut writer, intent)?;
    writer.flush()?;
    drop(writer);
    Ok(hex::encode(hash.finalize()))
}

impl Detach {
    fn load(engine: &SyncEngine, config: &Config) -> Result<Option<Self>> {
        if engine.managed_binding.is_some() {
            return Ok(None);
        }
        let limit = MARKER_OVERHEAD.saturating_add(config.device_id.len().saturating_mul(6));
        let Some((bytes, _)) = storage::read_optional_bounded(&engine.config_root, FILE, limit)?
        else {
            return Ok(None);
        };
        let marker: Self = serde_json::from_slice(&bytes)?;
        validate_id(&marker.set_id)?;
        if marker.version != 1
            || marker.app_id != engine.application_id()
            || marker.device_id != config.device_id
            || !is_hex(&marker.nonce, 32)
            || !is_hex(&marker.intent_hash, 64)
        {
            return Err(Error::Centeral(
                "Invalid offline detach record for this attachment store.".into(),
            ));
        }
        Ok(Some(marker))
    }

    // Any visible row (including the unchanged precommit row) or staged successor
    // owns its own state. A reused ID alone never authorizes file or intent cleanup.
    fn committed_intent(&self, config: &Config, store: &Store) -> Result<Option<usize>> {
        if config.sets.iter().any(|set| set.id == self.set_id)
            || store
                .entries
                .iter()
                .any(|stage| stage.set.id == self.set_id)
        {
            return Ok(None);
        }
        let index = store
            .offline
            .iter()
            .position(|intent| intent.set.id == self.set_id && intent.nonce == self.nonce);
        if let Some(index) = index
            && intent_hash(&store.offline[index])? == self.intent_hash
        {
            return Ok(Some(index));
        }
        Ok(None)
    }
}

impl SyncEngine {
    // The caller holds operation.lock and has completed the normal detach admission
    // and applied-file recovery. Preserve the ordinary creation intent through commit.
    pub(crate) fn prepare_offline_detach(&self, id: &str) -> Result<bool> {
        if self.managed_binding.is_some()
            || !self
                .config
                .sets
                .iter()
                .any(|set| set.id == id && set.account_id.is_none())
        {
            return Ok(false);
        }
        let Some(state) = state_existing(self)? else {
            return Ok(false);
        };
        let store = load_for(&state, self.application_id())?;
        let Some(intent) = store.offline.iter().find(|intent| intent.set.id == id) else {
            return Ok(false);
        };
        let marker = Detach {
            version: 1,
            app_id: self.application_id().to_owned(),
            device_id: self.config.device_id.clone(),
            set_id: id.to_owned(),
            nonce: intent.nonce.clone(),
            intent_hash: intent_hash(intent)?,
        };
        storage::atomic_write(&self.config_root, FILE, &serde_json::to_vec(&marker)?)?;
        Ok(true)
    }

    // Called only with a freshly loaded (or just committed) config under operation.lock.
    // Detach and reattachment own per-set file cleanup. Recover only the matching
    // intent here so a failure in an old baseline cannot block another folder.
    pub(crate) fn recover_offline_detach(&self) -> Result<()> {
        let Some(marker) = Detach::load(self, &self.config)? else {
            return Ok(());
        };
        // A rename may have succeeded before a previous directory sync failed.
        // Establish the observed config decision before discarding either witness.
        #[cfg(unix)]
        storage::sync_directory(&self.config_root)?;
        if let Some(state) = state_existing(self)? {
            let mut store = load_for(&state, self.application_id())?;
            if let Some(index) = marker.committed_intent(&self.config, &store)? {
                store.offline.remove(index);
                save_for(&state, &store, self.application_id())?;
            } else {
                // This also covers a prior intent removal whose final fsync failed.
                #[cfg(unix)]
                storage::sync_directory(&state)?;
            }
        }
        storage::remove(&self.config_root, FILE)?;
        #[cfg(unix)]
        storage::sync_directory(&self.config_root)?;
        Ok(())
    }
}

// Pin a config generation across the marker and journal reads. With no marker, a
// new detach cannot commit without replacing this config. With a marker, also
// check for retirement before using the journal snapshot.
pub(super) fn pending_snapshot(engine: &SyncEngine, state: &Dir) -> Result<(Config, Store)> {
    for _ in 0..3 {
        let name = engine.config_filename();
        let mut pinned = storage::read_name(&engine.config_root, name)?;
        let config = {
            let mut bytes = Vec::new();
            pinned.read_to_end(&mut bytes)?;
            engine.decode_store_config(&bytes)?
        };
        validate_config(&config)?;
        application_scope::check_config(&config, engine.application.as_ref())?;
        let marker = Detach::load(engine, &config)?;
        let mut store = load_for(state, engine.application_id())?;
        if store.offline.is_empty() || engine.managed_binding.is_some() {
            return Ok((config, store));
        }
        if marker.is_some() && marker != Detach::load(engine, &config)? {
            continue;
        }
        let original = pinned.metadata()?;
        let named = storage::read_name(&engine.config_root, name)?.metadata()?;
        if (named.dev(), named.ino()) != (original.dev(), original.ino()) {
            continue;
        }
        if let Some(marker) = marker
            && let Some(index) = marker.committed_intent(&config, &store)?
        {
            store.offline.remove(index);
        }
        return Ok((config, store));
    }
    Err(stale())
}
