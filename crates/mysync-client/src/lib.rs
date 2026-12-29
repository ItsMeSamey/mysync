// SPDX-License-Identifier: MIT
//! Stable native ABI. No process spawn, raw caller app id or generic TCP
//! fallback. Ordinary clients connect from their actual application process.
#![deny(unsafe_op_in_unsafe_fn)]
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;
