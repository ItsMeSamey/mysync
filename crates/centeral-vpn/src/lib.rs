//! Platform backends for explicitly approved Centeral VPN sessions.
//!
//! Enabling the Linux backend is a build capability, not permission to change
//! networking. The caller must obtain ordinary administrative authorization.
//! Backends never elevate themselves or change global forwarding settings.

#![forbid(unsafe_code)]

extern crate self as centeral_vpn;

#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub use mesh_helper::frontend as mesh_frontend;

pub mod negotiation;

#[cfg(all(target_os = "linux", feature = "linux-exit-node"))]
pub mod linux;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("VPN prerequisite unavailable: {0}")]
    Prerequisite(&'static str),
    #[error("VPN setup rejected: {0}")]
    Configuration(&'static str),
    #[error("VPN operating-system operation failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("VPN peer or Provider is unavailable")]
    Provider(#[from] centeral_sdk::Error),
    #[error(transparent)]
    Admission(#[from] centeral_sdk::vpn::VpnError),
    #[error("VPN command failed: {operation}")]
    Command { operation: &'static str },
    #[error("VPN command timed out: {0}")]
    Timeout(&'static str),
}

pub type Result<T> = std::result::Result<T, Error>;

#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod client_helper_dispatcher;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod client_helper_launcher;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod client_helper_main;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod client_helper_protocol;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod client_packet_protocol;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod descriptor_transfer;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod helper_entry;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod helper_packet_pump;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
#[path = "helper/protocol.rs"]
pub mod helper_protocol;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod helper_socket_registry;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
mod host_recovery_entry;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod host_recovery_protocol;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod inherited_socket;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod ip_plan;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod platform;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod resolved;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod route_executor;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod route_plan;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod runner;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod socket_mark;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub(crate) use centeral_sdk::underlay::wire as underlay_wire;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub(crate) use helper_protocol as protocol;
#[cfg(all(test, target_os = "linux", feature = "linux-backend"))]
mod runner_tests;
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub async fn run_privileged_helper() -> std::process::ExitCode {
    helper_entry::run().await
}

/// Desktop client protocol, packet codec and original-operation lifecycle.
/// Native route activation still requires a platform-specific backend and exclusion authority.
#[cfg(any(
    target_os = "windows",
    all(target_os = "linux", feature = "linux-backend")
))]
pub mod client;

#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod client_network_adapter;

#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod journal;

#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod recovery;

#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod helper_client;

#[cfg(all(
    target_os = "linux",
    any(feature = "linux-backend", feature = "linux-exit-node")
))]
mod host_packet_io;

#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod helper_host;

#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod helper_setup;

#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod helper_launcher;

#[cfg(all(target_os = "linux", feature = "linux-backend"))]
mod mesh_helper;

/// Pure subnet specification and planning; no helper dispatch or native readiness.
#[cfg(all(target_os = "linux", feature = "linux-backend"))]
pub mod subnet_helper;

#[cfg(any(windows, test))]
pub mod windows_helper_attachment;

#[cfg(windows)]
#[doc(hidden)]
pub mod windows_adapter_protocol;

#[cfg(any(windows, test))]
#[doc(hidden)]
pub mod windows_adapter_startup;

#[cfg(any(windows, test))]
#[doc(hidden)]
pub mod windows_adapter_elevated_bootstrap;

#[cfg(any(windows, all(test, target_os = "linux", feature = "linux-backend")))]
pub mod windows_admission_journal;

#[cfg(windows)]
#[doc(hidden)]
pub fn windows_nrpt_probe(
    configuration: &centeral_sdk::vpn::ClientConfiguration,
) -> std::io::Result<()> {
    centeral_vpn_windows_adapter::windows_nrpt::WindowsNrpt::probe(configuration)
}

#[cfg(windows)]
#[doc(hidden)]
pub fn windows_nrpt_profile(profile: &std::path::Path) -> std::io::Result<(u64, [u8; 16])> {
    centeral_vpn_windows_adapter::windows_nrpt::WindowsNrpt::profile_identity(profile)
}
