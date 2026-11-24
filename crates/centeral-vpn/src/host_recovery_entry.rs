//! Fixed recovery role: one authenticated request, no Open/listener/new allocation.
#![forbid(unsafe_code)]
use crate::host_recovery_protocol::{self as wire, RecoveryReply, RecoveryRequest};
use std::process::ExitCode;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

pub async fn run() -> ExitCode {
    let Ok((user, mut stream)) = crate::inherited_socket::take_recovery_socket() else {
        return ExitCode::from(2);
    };
    let request: RecoveryRequest =
        match tokio::time::timeout(Duration::from_secs(30), wire::read(&mut stream)).await {
            Ok(Ok(request)) => request,
            _ => return ExitCode::from(2),
        };
    // Never cancel a dispatched network-command future. The exact helper owns and joins its
    // cleanup operations even if the GUI closes its channel while this await is in progress.
    let result = crate::platform::recovery::recover_exit(user, &request).await;
    let passed = result.is_ok();
    let reply = match result {
        Ok(receipt) => RecoveryReply::Closed(receipt),
        Err(code) => RecoveryReply::Failed {
            request_id: request.request_id,
            code,
        },
    };
    let sent = matches!(
        tokio::time::timeout(Duration::from_secs(2), wire::write(&mut stream, &reply)).await,
        Ok(Ok(()))
    );
    let _ = stream.shutdown().await;
    if passed && sent {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}
