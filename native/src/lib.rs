//! Shared saved-folder screen for native CenteralSync hosts.

pub mod android_saved_catalog;
pub mod storage_model;
pub mod sync_view;

use std::path::Path;

use native_ui::app::{AppChanges, AppEvent};

use storage_model::load_saved_folders;
use sync_view::{REFRESH, SavedFoldersScreen};

/// Routes a host event and reloads the local store on open or explicit refresh.
pub fn update_at(
    screen: &mut SavedFoldersScreen,
    event: AppEvent,
    config_dir: &Path,
) -> AppChanges {
    let changes = match event {
        AppEvent::Opened(_) => screen.update(event),
        AppEvent::Action(REFRESH) => AppChanges::NONE,
        _ => return screen.update(event),
    };
    changes | screen.loaded(load_saved_folders(config_dir.to_path_buf()))
}
