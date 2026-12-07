#![forbid(unsafe_code)]

//! Account-bound desktop capture, media, and input for Centeral.
//!
//! Platform selection and session ownership are explicit. Native capture and
//! control are available only after the local host accepts sharing and the
//! operating system grants the requested access.

#[cfg(not(feature = "qa-app-id"))]
pub const APP_ID: &str = "com.smallthingz.centeral.desktop";
#[cfg(feature = "qa-app-id")]
pub const APP_ID: &str = "com.smallthingz.centeral.desktop.qa";

pub const PROTOCOL: &str = "centeral.desktop.v1";

pub mod capture_buffer;
pub mod types;

#[cfg(feature = "input")]
pub mod input;
#[cfg(feature = "portable-codec")]
pub mod portable_codec;
#[cfg(feature = "transport")]
pub mod transport;

#[cfg(feature = "provider-route")]
pub mod provider_route;
#[cfg(feature = "provider-route")]
pub mod sdk_datagram;

#[cfg(feature = "controller")]
pub mod backend;
#[cfg(feature = "controller")]
pub mod control_reply;
#[cfg(feature = "controller")]
pub mod controller;
#[cfg(feature = "controller")]
pub mod controller_route;
#[cfg(feature = "controller")]
mod operations;
#[cfg(feature = "controller")]
pub mod signaling;
#[cfg(feature = "controller")]
pub mod viewer_backend;

#[cfg(all(feature = "desktop", not(target_os = "android")))]
pub mod host_format;
#[cfg(all(feature = "desktop", not(target_os = "android")))]
pub mod host_platform;
#[cfg(all(feature = "desktop", not(target_os = "android")))]
pub mod host_runtime;
#[cfg(all(feature = "desktop", not(target_os = "android")))]
pub mod input_cleanup;
#[cfg(all(feature = "desktop", not(target_os = "android")))]
pub mod native_host;

#[cfg(all(target_os = "linux", feature = "linux-capture"))]
pub mod input_linux;
#[cfg(all(target_os = "linux", feature = "linux-capture"))]
pub mod linux_capture;
#[cfg(all(target_os = "linux", feature = "desktop"))]
pub mod linux_host_platform;
#[cfg(all(target_os = "linux", feature = "linux-capture"))]
pub mod portal_lifecycle;

#[cfg(all(target_os = "windows", feature = "windows-capture"))]
pub mod windows_capture;
#[cfg(all(
    target_os = "windows",
    feature = "windows-capture",
    feature = "controller"
))]
pub mod windows_catalog;
#[cfg(all(target_os = "windows", feature = "desktop"))]
pub mod windows_host;
#[cfg(all(target_os = "windows", feature = "windows-capture"))]
pub mod windows_input;

#[cfg(all(target_os = "macos", feature = "macos-capture"))]
pub mod mac_capture;
#[cfg(all(target_os = "macos", feature = "macos-capture", feature = "controller"))]
pub mod mac_catalog;
#[cfg(all(target_os = "macos", feature = "desktop"))]
pub mod mac_host;
#[cfg(all(target_os = "macos", feature = "macos-capture"))]
pub mod mac_input;
