//! Safe bindings for an original Windows socket and read-only adapter observations.
#![deny(unsafe_op_in_unsafe_fn)]
#[cfg(any(windows, test))]
mod observation;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use observation::AdapterDnsSettingsObservation;
#[cfg(windows)]
pub use windows::*;
