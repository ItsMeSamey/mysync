#![forbid(unsafe_code)]
//! Explicit QA-only native error fixture. Build/run this example on Linux.

// Unlike the ordinary root, this root includes only the two shared fixture items;
// it never enables cfg(test) for all the app's unit/widget test modules.
macro_rules! native_retry_fixture_item {
    ($item:item) => {
        $item
    };
}

#[path = "../src/app.rs"]
mod app;
#[path = "../src/desktop_application.rs"]
mod desktop_application;
#[path = "../src/startup.rs"]
mod startup;
use desktop_application::application;

#[cfg(target_os = "linux")]
fn main() -> Result<(), String> {
    app::native_provider_retry::run_if_requested()
}

#[cfg(not(target_os = "linux"))]
compile_error!("The Provider Retry native fixture example is Linux-only.");
