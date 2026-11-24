#![forbid(unsafe_code)]
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(all(windows, feature = "windows-adapter-helper"))]
fn main() -> std::process::ExitCode {
    use centeral_vpn::{
        windows_adapter_elevated_bootstrap::{
            accept_elevated_bootstrap, accept_elevated_dns_recovery,
            is_elevated_dns_recovery_argument, verify_ordinary_bootstrap_process,
        },
        windows_adapter_protocol::AdapterCleanup,
        windows_adapter_startup::{CLEANUP_GRACE, WindowsAdapterStartup},
        windows_helper_attachment::{attach_adapter_to_provider, from_sdk_pipe, from_sdk_stamp},
    };
    use std::{io, process::ExitCode, time::Duration};
    use tokio::{sync::watch, time::sleep};

    enum Bootstrap {
        Ordinary(WindowsAdapterStartup),
        Elevated(String),
        DnsRecovery(String),
    }
    let mut arguments = std::env::args_os().skip(1);
    let bootstrap = match (arguments.next(), arguments.next()) {
        (None, None) => {
            if verify_ordinary_bootstrap_process().is_err() {
                return ExitCode::FAILURE;
            }
            let Ok(startup) = WindowsAdapterStartup::read(&mut io::stdin().lock()) else {
                return ExitCode::FAILURE;
            };
            Bootstrap::Ordinary(startup)
        }
        (Some(argument), None) => {
            let Ok(argument) = argument.into_string() else {
                return ExitCode::FAILURE;
            };
            if is_elevated_dns_recovery_argument(&argument) {
                Bootstrap::DnsRecovery(argument)
            } else {
                Bootstrap::Elevated(argument)
            }
        }
        _ => return ExitCode::FAILURE,
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return ExitCode::FAILURE;
    };
    runtime.block_on(async move {
        let startup = match bootstrap {
            Bootstrap::Ordinary(startup) => startup,
            Bootstrap::DnsRecovery(argument) => {
                // The mode does not initialize Wintun or enter VPN lifecycle.
                return if accept_elevated_dns_recovery(&argument).await.is_ok() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                };
            }
            Bootstrap::Elevated(argument) => match accept_elevated_bootstrap(&argument).await {
                Ok(startup) => startup,
                Err(_) => return ExitCode::FAILURE,
            },
        };
        let Ok((attach_deadline, stage_deadline)) = startup.deadlines() else {
            return ExitCode::FAILURE;
        };
        let Some(cleanup_deadline) = stage_deadline.checked_add(CLEANUP_GRACE) else {
            return ExitCode::FAILURE;
        };
        let lease_expiry = startup.lease_expires_at_unix_seconds;
        let name = from_sdk_pipe(&startup.pipe);
        let provider = from_sdk_stamp(&startup.provider);
        // The original Provider's process pin and Close messages carry its lifecycle.
        let (_local_stop, stopped) = watch::channel(false);
        let Ok(mut stage) = attach_adapter_to_provider(
            &name,
            &provider,
            startup.hello,
            attach_deadline.min(stage_deadline),
            stopped,
        )
        .await
        else {
            return ExitCode::FAILURE;
        };
        let result = stage
            .serve_after_local_setup_click(stage_deadline, cleanup_deadline, lease_expiry)
            .await;
        if matches!(result, Ok(AdapterCleanup::Closed)) {
            return ExitCode::SUCCESS;
        }
        // The exchange deadline is independent of native ownership. Keep the
        // original process alive until its retained registration confirms closure.
        if stage.retry_adapter_cleanup() == AdapterCleanup::Closed {
            return ExitCode::FAILURE;
        }
        eprintln!("Centeral Windows adapter cleanup pending in the original helper");
        let mut retry = Duration::from_secs(2);
        loop {
            sleep(retry).await;
            if stage.retry_adapter_cleanup() == AdapterCleanup::Closed {
                return ExitCode::FAILURE;
            }
            retry = retry.saturating_mul(2).min(Duration::from_secs(60));
        }
    })
}

#[cfg(not(all(windows, feature = "windows-adapter-helper")))]
fn main() -> std::process::ExitCode {
    std::process::ExitCode::FAILURE
}
