use std::path::PathBuf;

use centeralsync_mode::SyncMode;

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
#[cfg(not(target_os = "android"))]
pub fn load_saved_folders(config_dir: PathBuf) -> centeralsync_core::Result<Vec<SavedFolder>> {
    let engine = centeralsync_core::SyncEngine::open(config_dir)?;
    Ok(engine
        .into_sets()
        .into_iter()
        .map(|set| SavedFolder {
            id: set.id,
            account_id: set.account_id,
            name: set.name,
            local_root: set.local_root,
            mode: set.mode,
            enabled: set.enabled,
            last_sync_ms: set.last_sync_ms,
            preserved_copy_count: set.preserved_copies.len(),
        })
        .collect())
}
