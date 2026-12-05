use std::path::PathBuf;

use centeralsync_core::{Result, SyncEngine, SyncMode};

/// Saved attachment details from one successful native store load.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SavedFolder {
    pub id: String,
    pub account_id: Option<String>,
    pub name: String,
    pub local_root: PathBuf,
    pub mode: SyncMode,
    pub enabled: bool,
    pub last_sync_ms: Option<u64>,
    pub preserved_copy_count: usize,
}

/// Opens the native store on each call and returns all saved folders in store order.
pub fn load_saved_folders(config_dir: PathBuf) -> Result<Vec<SavedFolder>> {
    let engine = SyncEngine::open(config_dir)?;
    Ok(engine
        .sets()
        .iter()
        .map(|set| SavedFolder {
            id: set.id.clone(),
            account_id: set.account_id.clone(),
            name: set.name.clone(),
            local_root: set.local_root.clone(),
            mode: set.mode,
            enabled: set.enabled,
            last_sync_ms: set.last_sync_ms,
            preserved_copy_count: set.preserved_copies.len(),
        })
        .collect())
}
