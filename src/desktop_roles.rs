// SPDX-License-Identifier: MIT
//! Concrete library-side entry points for the one native Linux executable.
//! Keep the existing service/command/session implementations in the same
//! code-generation crate as their original async runtime and serde types.
//! The dispatcher retains only role selection, GUI loader and FFI ownership.
//! These are internal Rust entry points, not a new C ABI or executable.

#[path = "bin/centeral-account.rs"]
mod account;
#[path = "bin/centeral-passwords.rs"]
mod passwords;
#[path = "bin/centeral-provider.rs"]
mod provider;

use std::{ffi::OsString, os::fd::OwnedFd, process::ExitCode};

// A concrete, explicitly non-inlined boundary prevents opaque service
// futures from being instantiated a second time in the launcher crate.
#[inline(never)]
pub fn provider_main(args: Vec<OsString>) -> ExitCode {
    provider::run_cli(args)
}

#[inline(never)]
pub fn wake_main() -> ExitCode {
    match passwords::wake() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("MySync wake failed: {error}");
            ExitCode::FAILURE
        }
    }
}

#[inline(never)]
pub fn account_ui_request(bytes: &[u8], cancellation: OwnedFd) -> Vec<u8> {
    account::run_ui_request(bytes, cancellation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn invalid_provider_arguments_refused_before_admission() {
        assert_eq!(provider_main(vec![OsString::from("invalid")]), ExitCode::from(2));
    }

    #[test]
    fn ui_boundary_preserves_exact_original_cancel_and_invalid_command() {
        let (read, write) = UnixStream::pair().unwrap();
        read.set_nonblocking(true).unwrap();
        drop(write);
        let cancelled: serde_json::Value =
            serde_json::from_slice(&account_ui_request(b"{}", read.into())).unwrap();
        assert_eq!(
            cancelled["error"],
            "Account request interrupted. Refresh before retrying."
        );
        let (read, _write) = UnixStream::pair().unwrap();
        read.set_nonblocking(true).unwrap();
        let invalid: serde_json::Value =
            serde_json::from_slice(&account_ui_request(b"{}", read.into())).unwrap();
        assert_eq!(invalid["error"], "Invalid account command.");
    }
}
