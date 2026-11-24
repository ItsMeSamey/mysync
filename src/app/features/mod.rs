//! Built-in tools share the active Provider's account and lifetime.

#[cfg(feature = "legacy-client-regressions")]
pub mod desktops;
pub mod files;
// Real Linux root/session/copy owners back the main Files Shared folders pane.
#[cfg(target_os = "linux")]
pub(crate) mod shared_folders;
#[cfg(target_os = "linux")]
pub(crate) mod shared_folders_copy;
#[cfg(target_os = "linux")]
pub(crate) mod shared_folders_requester;
#[cfg(target_os = "linux")]
pub(crate) mod shared_folders_upload;
#[cfg(target_os = "linux")]
use crate::app::managed_app::folder_picker::portal as managed_folder_picker;
pub mod network_vpn;
#[cfg(all(target_os = "linux", feature = "linux-vpn"))]
mod network_vpn_core;
#[cfg(feature = "legacy-client-regressions")]
pub mod ssh;
pub mod transfers;
// Provider-backed measurements are compiled by the library test wrapper.
#[cfg(test)]
macro_rules! transfer_loopback_goodput_test {
    () => {};
}
mod transfers_core;
pub mod tunnels;
mod tunnels_core;

pub(super) use transfers_core::APP_ID as TRANSFERS_APP_ID;
pub(super) use tunnels_core::APP_ID as TUNNELS_APP_ID;

mod context;
pub use context::Context;

pub mod managed;
pub mod managed_files_view;
