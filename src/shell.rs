#![forbid(unsafe_code)]
use centeral_sdk::host_control::HostEndpoint;
use centeralssh_host::{Host, HostConfig};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;

enum HostState {
    Stopped,
    Running(Host),
    Stopping(JoinHandle<std::io::Result<()>>),
    Failed(String),
}
static SHELL_HOST: Mutex<HostState> = Mutex::const_new(HostState::Stopped);

type HostCompletion = watch::Receiver<Option<Result<(), String>>>;

fn completion_error(completion: &HostCompletion) -> Option<String> {
    match completion.borrow().as_ref() {
        Some(Err(error)) => Some(format!("The local shell host stopped: {error}")),
        Some(Ok(())) => Some("The local shell host stopped unexpectedly".into()),
        None if completion.has_changed().is_err() => {
            Some("The local shell host task ended without a completion result".into())
        }
        None => None,
    }
}

fn live_endpoint(
    endpoint: HostEndpoint,
    completion: &HostCompletion,
) -> Result<HostEndpoint, String> {
    match completion_error(completion) {
        Some(error) => Err(error),
        None => Ok(endpoint),
    }
}

/// Inspect this process's current host without starting or replacing it.
/// Cleanup stays with the caller's existing serialized shutdown operation.
pub async fn check_server() -> Result<(), String> {
    let state = SHELL_HOST.lock().await;
    match &*state {
        HostState::Stopped => Ok(()),
        HostState::Running(host) => live_endpoint(host.endpoint(), &host.completion()).map(|_| ()),
        HostState::Stopping(_) => Err("the local shell host is still stopping".into()),
        HostState::Failed(error) => Err(error.clone()),
    }
}

/// Wait on this endpoint's notification only; never take its host or shutdown task.
pub async fn wait_server(endpoint: &HostEndpoint) -> Result<(), String> {
    let completion = {
        let state = SHELL_HOST.lock().await;
        match &*state {
            HostState::Running(host) if host.endpoint() == *endpoint => host.completion(),
            HostState::Failed(error) => return Err(error.clone()),
            _ => return Err("the local shell host is no longer the selected endpoint".into()),
        }
    };
    wait_for_completion(completion).await
}

async fn wait_for_completion(mut completion: HostCompletion) -> Result<(), String> {
    loop {
        if let Some(error) = completion_error(&completion) {
            return Err(error);
        }
        // A closed sender also wakes us after a task panic. Its notification is
        // not a successful cleanup result; shutdown_server still owns the join.
        let _ = completion.changed().await;
    }
}

pub async fn ensure_server() -> Result<HostEndpoint, String> {
    let mut state = SHELL_HOST.lock().await;
    match &*state {
        HostState::Running(host) => {
            return live_endpoint(host.endpoint(), &host.completion());
        }
        HostState::Stopping(_) => return Err("the local shell host is still stopping".into()),
        HostState::Failed(error) => return Err(error.clone()),
        HostState::Stopped => {}
    }
    let host = Host::start(HostConfig::system_shell(None))
        .await
        .map_err(|error| format!("could not start the local shell host: {error}"))?;
    let endpoint = host.endpoint();
    *state = HostState::Running(host);
    Ok(endpoint)
}

pub async fn shutdown_server() -> Result<(), String> {
    let mut state = SHELL_HOST.lock().await;
    if matches!(*state, HostState::Running(_)) {
        let HostState::Running(host) = std::mem::replace(&mut *state, HostState::Stopped) else {
            unreachable!()
        };
        *state = HostState::Stopping(tokio::spawn(host.shutdown()));
    }
    let result = match &mut *state {
        HostState::Stopped => return Ok(()),
        HostState::Failed(error) => return Err(error.clone()),
        HostState::Stopping(task) => task
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result.map_err(|error| error.to_string())),
        HostState::Running(_) => unreachable!(),
    };
    // The handle stays in Stopping if this caller is cancelled while waiting.
    // Another caller must observe that same result, never start a replacement.
    *state = match &result {
        Ok(()) => HostState::Stopped,
        Err(error) => HostState::Failed(error.clone()),
    };
    result
}

#[cfg(test)]
#[path = "../crates/centeralssh-host/src/output.rs"]
mod output;
#[cfg(test)]
#[path = "shell_tests.rs"]
mod tests;
