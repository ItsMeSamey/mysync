//! Validated installed Linux helper entry. The GUI and Provider stay unprivileged.
#![forbid(unsafe_code)]
use crate::{client_helper_main, inherited_socket, platform, protocol, runner};
use protocol::{FailureCode, Frame, HelperControl};
use std::process::ExitCode;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

pub async fn run() -> ExitCode {
    let argument = std::env::args_os().nth(1);
    if argument.as_deref().and_then(std::ffi::OsStr::to_str) == Some(crate::mesh_helper::ARGUMENT) {
        return match crate::mesh_helper::helper_main::run().await {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) | Err(_) => ExitCode::from(1),
        };
    }
    if argument.as_deref().and_then(std::ffi::OsStr::to_str)
        == Some(crate::host_recovery_protocol::ARGUMENT)
    {
        return crate::host_recovery_entry::run().await;
    }
    if matches!(
        argument.as_deref().and_then(std::ffi::OsStr::to_str),
        Some("--client-internet-stdio-v1" | "--client-private-networks-stdio-v1")
    ) {
        // The client role performs its own exact argument/root/UID/inherited-socket validation.
        // Nothing in the GUI or Provider process is elevated by this dispatch.
        return match client_helper_main::run_client_role().await {
            Ok(outcome) if outcome.passed() => ExitCode::SUCCESS,
            Ok(_) | Err(_) => ExitCode::from(1),
        };
    }

    if matches!(
        argument.as_deref().and_then(std::ffi::OsStr::to_str),
        Some(
            crate::subnet_helper::role::CONSUMER_ARGUMENT
                | crate::subnet_helper::role::ROUTER_ARGUMENT
        )
    ) {
        // Exact inherited role/UID/PID/socket validation precedes any allocation.
        // Both fixed roles reach the retained executor; Provider review and
        // confirmation are enforced separately. Dispatch alone does not establish
        // successful routing or cleanup.
        return match crate::subnet_helper::helper_main::run().await {
            Ok(true) => ExitCode::SUCCESS,
            Ok(false) | Err(_) => ExitCode::from(1),
        };
    }

    // No network operation can precede the exact root/UID/socket/mode/namespace checks.
    let Ok(mut inherited) = inherited_socket::take_inherited_socket() else {
        return ExitCode::from(2);
    };
    let backend = match platform::LinuxBackend::from_installed_configuration() {
        Ok(backend) => backend,
        Err(_) => {
            if let Ok(frame) = Frame::Helper(HelperControl::Failed {
                code: FailureCode::CapabilityUnavailable,
            })
            .encode()
            {
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    inherited.stream.write_all(&frame),
                )
                .await;
            }
            let _ = inherited.stream.shutdown().await;
            return ExitCode::from(1);
        }
    };
    let result = runner::run(backend, inherited.stream, inherited.user, inherited.mode).await;
    let resources_closed = result
        .cleanup
        .as_ref()
        .is_none_or(protocol::CleanupOutcome::complete);
    let ordinary_stop = matches!(
        result.terminal,
        None | Some(
            FailureCode::Cancelled | FailureCode::OwnerDisconnected | FailureCode::LeaseExpired
        )
    );
    if resources_closed && result.reader_joined && result.writer_joined && ordinary_stop {
        // Child exit and a delivered Closed receipt remain separate observations.
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}
