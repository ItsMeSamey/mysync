#![forbid(unsafe_code)]

// Exercise the production policy on every desktop target. These tests do not
// emulate AppKit or claim to validate an actual native macOS termination loop.
#[path = "../crates/winit/src/platform_impl/macos/termination.rs"]
mod termination;
