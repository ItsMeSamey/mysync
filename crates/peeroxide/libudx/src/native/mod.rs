pub mod async_stream;
pub mod congestion;
pub mod header;
pub mod network;
pub mod runtime;
pub mod socket;
pub mod stream;

#[cfg(unix)]
pub(crate) mod underlay;

#[cfg(windows)]
#[path = "underlay_windows.rs"]
pub(crate) mod underlay;

#[cfg(all(test, unix))]
mod socket_underlay_tests;

#[cfg(any(windows, test))]
mod admission;

#[cfg(any(windows, test))]
mod option_debt;
