#![forbid(unsafe_code)]

//! Platform-neutral Centeral provider runtime.

pub mod account;
mod backend;
pub mod net;
pub mod service;
#[cfg(feature = "tui")]
pub mod tui;
