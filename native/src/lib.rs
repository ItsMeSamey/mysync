//! Shared saved-folder screen for native CenteralSync hosts.

pub mod android_saved_catalog;
pub mod storage_model;
pub mod sync_view;

#[cfg(not(target_os = "android"))]
use native_ui::app::{AppChanges, AppEvent};

/// Routes a host event and reloads the local store on open or explicit refresh.
#[cfg(not(target_os = "android"))]
pub fn update_at(
    screen: &mut sync_view::SavedFoldersScreen,
    event: AppEvent,
    config_dir: &std::path::Path,
) -> AppChanges {
    let changes = match event {
        AppEvent::Opened(_) => screen.update(event),
        AppEvent::Action(sync_view::REFRESH) => AppChanges::NONE,
        _ => return screen.update(event),
    };
    changes | screen.loaded(storage_model::load_saved_folders(config_dir.to_path_buf()))
}
