#![forbid(unsafe_code)]

//! Explicit focused Engine fixture entry point.
// Ordinary and all-targets testing never arm this private fixture target.
// Cargo supplies the package library as `--extern centeral` for this test
// target. Use a root declaration so the owned Controller fixture resolves
// to this test crate, including its private Provider pair.
#[cfg(all(test, target_os = "linux", centeral_focused_engine_harness))]
extern crate self as centeral;

#[cfg(all(test, target_os = "linux", centeral_focused_engine_harness))]
pub mod account;
#[cfg(all(test, target_os = "linux", centeral_focused_engine_harness))]
mod backend;
#[cfg(all(test, target_os = "linux", centeral_focused_engine_harness))]
pub mod net;
#[cfg(all(test, target_os = "linux", centeral_focused_engine_harness))]
pub mod service;
#[cfg(all(
    test,
    target_os = "linux",
    feature = "tui",
    centeral_focused_engine_harness
))]
mod installed_app_search;
#[cfg(all(
    test,
    target_os = "linux",
    feature = "tui",
    centeral_focused_engine_harness
))]
pub mod tui;

#[cfg(all(test, target_os = "linux", centeral_focused_engine_harness))]
#[path = "app/features/shared_folders_fixture.rs"]
mod shared_folders_fixture;
#[cfg(all(test, target_os = "linux", centeral_focused_engine_harness))]
#[path = "app/features/transfer_goodput.rs"]
mod transfer_goodput;

#[cfg(not(test))]
fn main() {}
