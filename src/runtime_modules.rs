pub mod account;
#[cfg(any(feature = "desktop", feature = "tui"))]
pub mod installed_app_search;
mod backend;
pub mod net;
pub mod service;
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub mod desktop_notifications;
#[cfg(feature = "tui")]
pub mod tui;

#[cfg(test)]
#[path = "app/features/transfer_goodput.rs"]
mod transfer_goodput;

// The owned fixture includes the unchanged desktop Controller beside its
// original private Provider pair, following transfer_goodput's convention.
#[cfg(any(
    all(test, target_os = "linux", feature = "desktop"),
    all(target_os = "linux", feature = "desktop-owned-data")
))]
extern crate self as centeral;
#[cfg(all(test, target_os = "linux", feature = "desktop"))]
#[path = "app/features/shared_folders_fixture.rs"]
mod shared_folders_fixture;

// Native one-off own-account sender, independent of the retired desktop UI.
#[cfg(all(target_os = "linux", feature = "desktop-provider-owner"))]
pub mod direct_file_sender;

// Normal single executable uses concrete, library-side role boundaries.
#[cfg(all(target_os = "linux", feature = "desktop-owned-data"))]
#[doc(hidden)]
pub mod desktop_roles;
