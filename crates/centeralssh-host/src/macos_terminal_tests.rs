//! Native startup-capability contract, separate from interactive PTY scenarios.
//! An unavailable API or denied observation must be reported before host creation.
use super::{Host, HostConfig, pty_process};
use std::path::PathBuf;

#[tokio::test]
async fn terminal_start_matches_platform_preflight_and_closes_any_created_host() {
    assert!(Host::terminal_hosting_supported());
    let preflight = pty_process::check_available();
    let config = HostConfig::local_command(
        PathBuf::from("/centeral-test-no-terminal-command"),
        Vec::new(),
        None,
    );
    let started = Host::start_terminal(config).await;
    match (preflight, started) {
        (Ok(()), Ok(host)) => {
            // No session was connected, so no command was started. Join the
            // owned listener even if a later assertion would fail.
            host.shutdown().await.expect("capability-only host closed");
        }
        (Err(expected), Err(actual)) => {
            assert_eq!(actual.kind(), expected.kind());
            assert_eq!(actual.to_string(), expected.to_string());
            eprintln!("macOS terminal capability unavailable: {actual}; no PTY scenario executed");
        }
        (Ok(()), Err(error)) => {
            panic!("terminal startup failed after successful preflight: {error}")
        }
        (Err(expected), Ok(host)) => {
            let cleanup = host.shutdown().await;
            panic!("startup ignored preflight error {expected}; cleanup={cleanup:?}");
        }
    }
}
