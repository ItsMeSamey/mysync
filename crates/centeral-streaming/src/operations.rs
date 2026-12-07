#![forbid(unsafe_code)]

use centeral_sdk::Client;
use centeral_sdk::protocol::{AccountRecord, ConnectionStatus, DeviceRecord, Target};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};

const SEND_TIMEOUT: Duration = Duration::from_secs(5);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_DISCOVERY_TARGETS: usize = 31;
const MAX_RETAINED_ERRORS: usize = 32;
const MAX_PENDING_FAILURES: usize = 24;

/// Signaling only: input and video never enter the durable Provider message log.
pub struct Outbound {
    pub target: Target,
    pub payload: Vec<u8>,
    pub critical: bool,
    /// Session retirement cancels negotiation, but not Stop/Declined messages.
    pub cancel: Option<watch::Receiver<bool>>,
    /// Confirms SDK request completion, not remote application consumption.
    pub completion: Option<oneshot::Sender<Result<(), String>>>,
}

impl std::fmt::Debug for Outbound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Outbound")
            .field("critical", &self.critical)
            .field("payload_bytes", &self.payload.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct OutboxFailure {
    pub critical: bool,
    pub error: String,
    pub operation_id: Option<String>,
}

struct PendingFailure {
    failure: OutboxFailure,
    cancel: Option<watch::Receiver<bool>>,
}

enum Next {
    Stop,
    Critical(Option<Outbound>),
    Discovery(Option<Outbound>),
    FailurePublished,
}

async fn cancelled(stop: &mut watch::Receiver<bool>) {
    loop {
        if *stop.borrow_and_update() {
            return;
        }
        if stop.changed().await.is_err() {
            return;
        }
    }
}

async fn operation_cancelled(cancel: &mut Option<watch::Receiver<bool>>) {
    match cancel {
        Some(cancel) => cancelled(cancel).await,
        None => std::future::pending::<()>().await,
    }
}

fn operation_is_cancelled(cancel: &Option<watch::Receiver<bool>>) -> bool {
    cancel
        .as_ref()
        .is_some_and(|cancel| *cancel.borrow() || cancel.has_changed().is_err())
}

fn operation_id(payload: &[u8]) -> Option<String> {
    use crate::signaling::Signal;
    match crate::signaling::decode(payload).ok()?.body {
        Signal::Probe { id, .. }
        | Signal::Challenge { id, .. }
        | Signal::Confirm { id, .. }
        | Signal::Accepted { id, .. }
        | Signal::Offer { id, .. }
        | Signal::Answer { id, .. }
        | Signal::Declined { id }
        | Signal::Stop { id } => Some(id),
        Signal::ProviderRoute { signal } => Some(signal.stream_id().to_owned()),
        Signal::Discover { .. } | Signal::Available { .. } => None,
    }
}

// Discovery candidates may be offline while other hosts are available. Keep
// those errors visible, but identify the individual probe/reply rather than
// presenting it as a failure of all desktop signaling. IDs are public and
// abbreviated only for display; no payload or invitation is formatted.
fn signaling_context(payload: &[u8], target: &Target, critical: bool) -> String {
    use crate::signaling::Signal;
    let action = if critical {
        None
    } else {
        match crate::signaling::decode(payload)
            .ok()
            .map(|envelope| envelope.body)
        {
            Some(Signal::Discover { .. }) => Some("Discovery probe"),
            Some(Signal::Available { .. }) => Some("Discovery reply"),
            _ => None,
        }
    };
    let Some(action) = action else {
        return "Desktop signaling".into();
    };
    let (kind, id) = match target {
        Target::Account { public_key } => ("account", public_key),
        Target::AccountDevice { device_id, .. } | Target::Device { device_id } => {
            ("device", device_id)
        }
        Target::Group { group_id } => ("group", group_id),
    };
    let mut short: String = id.chars().take(12).collect();
    if id.chars().count() > 12 {
        short.push('…');
    }
    format!("{action} to {kind} {short}")
}

fn retain_error(errors: &mut Vec<String>, error: String) {
    if errors.len() < MAX_RETAINED_ERRORS {
        errors.push(error);
    } else if errors
        .last()
        .is_none_or(|last| last != "Further desktop signaling errors were omitted")
    {
        // Reserve one bounded aggregate instead of retaining an unbounded error log.
        if let Some(last) = errors.last_mut() {
            *last = "Further desktop signaling errors were omitted".into();
        }
    }
}

fn complete(
    completion: &mut Option<oneshot::Sender<Result<(), String>>>,
    result: Result<(), String>,
) {
    if let Some(completion) = completion.take() {
        let _ = completion.send(result);
    }
}

fn defer_failure(
    pending: &mut VecDeque<PendingFailure>,
    failure: OutboxFailure,
    cancel: Option<watch::Receiver<bool>>,
) {
    pending.retain(|pending| !operation_is_cancelled(&pending.cancel));
    if operation_is_cancelled(&cancel) {
        return;
    }
    if !failure.critical {
        return;
    }
    if let Some(existing) = pending
        .iter_mut()
        .find(|existing| existing.failure.operation_id == failure.operation_id)
    {
        *existing = PendingFailure { failure, cancel };
        return;
    }
    if pending.len() == MAX_PENDING_FAILURES {
        // Retired requests were removed above. Prefer an unfenced terminal result
        // (whose completion already returned) over any still-live negotiation.
        if let Some(index) = pending.iter().position(|pending| pending.cancel.is_none()) {
            pending.remove(index);
        } else {
            pending.pop_front();
        }
    }
    pending.push_back(PendingFailure { failure, cancel });
}

fn close_queues(
    critical_rx: &mut mpsc::Receiver<Outbound>,
    discovery_rx: &mut mpsc::Receiver<Outbound>,
    errors: &mut Vec<String>,
) {
    critical_rx.close();
    discovery_rx.close();
    let mut critical_pending = 0;
    while let Ok(mut message) = critical_rx.try_recv() {
        if !operation_is_cancelled(&message.cancel) {
            critical_pending += 1;
        }
        complete(
            &mut message.completion,
            Err("Desktop signaling was discarded before dispatch".into()),
        );
    }
    while let Ok(mut message) = discovery_rx.try_recv() {
        complete(
            &mut message.completion,
            Err("Desktop discovery signaling was discarded before dispatch".into()),
        );
    }
    if critical_pending != 0 {
        retain_error(
            errors,
            format!("{critical_pending} queued desktop signaling messages were not dispatched"),
        );
    }
    // Both receivers are dropped by the sole worker after this function returns.
}

/// Own this future in a retained JoinHandle and await it during workspace shutdown.
/// SDK requests use fresh connections: cancelling a request does not desynchronise
/// another request, but a cancelled send may already have reached the Provider.
pub async fn send_messages(
    client: Arc<Client>,
    mut critical_rx: mpsc::Receiver<Outbound>,
    mut discovery_rx: mpsc::Receiver<Outbound>,
    mut stop: watch::Receiver<bool>,
    failures: mpsc::Sender<OutboxFailure>,
) -> Vec<String> {
    let mut retained_errors = Vec::new();
    let mut critical_open = true;
    let mut discovery_open = true;
    let mut pending_failures = VecDeque::new();
    let mut observer_open = true;
    loop {
        pending_failures
            .retain(|pending: &PendingFailure| !operation_is_cancelled(&pending.cancel));
        if *stop.borrow() || stop.has_changed().is_err() {
            close_queues(&mut critical_rx, &mut discovery_rx, &mut retained_errors);
            return retained_errors;
        }
        if !critical_open && !discovery_open {
            return retained_errors;
        }
        let next = tokio::select! {
            biased;
            _ = cancelled(&mut stop) => Next::Stop,
            message = critical_rx.recv(), if critical_open => Next::Critical(message),
            permit = failures.reserve(), if observer_open && !pending_failures.is_empty() => {
                match permit {
                    Ok(permit) => {
                        if let Some(pending) = pending_failures.pop_front() { permit.send(pending.failure); }
                    }
                    Err(_) => { observer_open = false; pending_failures.clear(); }
                }
                Next::FailurePublished
            }
            message = discovery_rx.recv(), if discovery_open => Next::Discovery(message),
        };
        let mut outbound = match next {
            Next::Stop => {
                close_queues(&mut critical_rx, &mut discovery_rx, &mut retained_errors);
                return retained_errors;
            }
            Next::Critical(Some(message)) | Next::Discovery(Some(message)) => message,
            Next::Critical(None) => {
                critical_open = false;
                continue;
            }
            Next::Discovery(None) => {
                discovery_open = false;
                continue;
            }
            Next::FailurePublished => continue,
        };
        if operation_is_cancelled(&outbound.cancel) {
            complete(
                &mut outbound.completion,
                Err("The desktop session ended before signaling was dispatched".into()),
            );
            continue;
        }
        if *stop.borrow() || stop.has_changed().is_err() {
            complete(
                &mut outbound.completion,
                Err("Desktop signaling was not dispatched before shutdown".into()),
            );
            if outbound.critical {
                retain_error(
                    &mut retained_errors,
                    "A desktop signaling message was not dispatched before shutdown".into(),
                );
            }
            close_queues(&mut critical_rx, &mut discovery_rx, &mut retained_errors);
            return retained_errors;
        }
        let critical = outbound.critical;
        let operation_id = operation_id(&outbound.payload);
        let context = signaling_context(&outbound.payload, &outbound.target, critical);
        let sent = tokio::select! {
            biased;
            _ = cancelled(&mut stop) => {
                complete(&mut outbound.completion, Err("Desktop signaling stopped while delivery was unconfirmed".into()));
                if critical {
                    retain_error(&mut retained_errors, "Desktop signaling stopped while delivery was unconfirmed".into());
                }
                close_queues(&mut critical_rx, &mut discovery_rx, &mut retained_errors);
                return retained_errors;
            }
            _ = operation_cancelled(&mut outbound.cancel) => None,
            result = tokio::time::timeout(
                SEND_TIMEOUT,
                client.send_message(outbound.target, crate::signaling::PROTOCOL, outbound.payload),
            ) => Some(result),
        };
        let error = match sent {
            Some(Ok(Ok(()))) => {
                complete(&mut outbound.completion, Ok(()));
                continue;
            }
            Some(Ok(Err(error))) => format!("{context} failed: {error}"),
            Some(Err(_)) => format!("{context} timed out; delivery is unconfirmed"),
            None => "The desktop session ended while signaling delivery was unconfirmed".into(),
        };
        complete(&mut outbound.completion, Err(error.clone()));
        if critical || !retained_errors.contains(&error) {
            retain_error(&mut retained_errors, error.clone());
        }
        let failure = OutboxFailure {
            critical,
            error,
            operation_id,
        };
        // Observation must not block delivery or stop a healthy session. Repeated
        // discovery failures can be dropped here; current-operation failures wait
        // in a small keyed inbox and publish alongside subsequent message work.
        if observer_open {
            match failures.try_send(failure) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(failure)) => {
                    defer_failure(&mut pending_failures, failure, outbound.cancel)
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    observer_open = false;
                    pending_failures.clear();
                }
            }
        }
    }
}

/// Returns Provider-authorized candidates, not a claim that a desktop host is
/// present. The controller must obtain a fresh capability response from each.
/// The UI may request any particular device regardless of the 31-item broad
/// discovery batch; callers should page broad discovery for larger accounts.
pub async fn discover_targets(
    client: Arc<Client>,
    account: String,
    target: Option<Target>,
    stop: watch::Receiver<bool>,
) -> Result<Vec<Target>, String> {
    discover_targets_page(client, account, target, 0, stop).await
}

pub async fn discover_targets_page(
    client: Arc<Client>,
    account: String,
    target: Option<Target>,
    offset: usize,
    mut stop: watch::Receiver<bool>,
) -> Result<Vec<Target>, String> {
    let operation = async {
        match target {
            Some(target @ Target::Device { .. }) => {
                let devices = client.devices().await.map_err(|error| error.to_string())?;
                select_targets(&account, Some(target), &[], &devices, offset)
            }
            Some(target @ Target::Account { .. }) | Some(target @ Target::AccountDevice { .. }) => {
                let people = client.people().await.map_err(|error| error.to_string())?;
                select_targets(&account, Some(target), &people, &[], offset)
            }
            Some(Target::Group { .. }) => Err("Choose one desktop device".into()),
            None => {
                let (people, devices) = tokio::try_join!(client.people(), client.devices())
                    .map_err(|error| error.to_string())?;
                select_targets(&account, None, &people, &devices, offset)
            }
        }
    };
    tokio::select! {
        biased;
        _ = cancelled(&mut stop) => Err("Desktop discovery was cancelled".into()),
        result = tokio::time::timeout(DISCOVERY_TIMEOUT, operation) =>
            result.map_err(|_| "Desktop discovery timed out".to_owned())?,
    }
}

fn select_targets(
    account: &str,
    requested: Option<Target>,
    people: &[AccountRecord],
    devices: &[DeviceRecord],
    offset: usize,
) -> Result<Vec<Target>, String> {
    if let Some(target) = requested {
        let permitted = match &target {
            Target::Device { device_id } => devices
                .iter()
                .any(|device| device.id == *device_id && !device.current && !device.revoked),
            Target::Account { public_key } | Target::AccountDevice { public_key, .. } => {
                !public_key.eq_ignore_ascii_case(account)
                    && people.iter().any(|person| {
                        person.public_key.eq_ignore_ascii_case(public_key)
                            && person.status == ConnectionStatus::Connected
                    })
            }
            Target::Group { .. } => false,
        };
        return if permitted {
            Ok(vec![target])
        } else {
            Err("The selected desktop target is not currently available to this account".into())
        };
    }
    let own_devices = devices
        .iter()
        .filter(|device| !device.current && !device.revoked)
        .map(|device| Target::Device {
            device_id: device.id.clone(),
        });
    let connected = people
        .iter()
        .filter(|person| {
            person.status == ConnectionStatus::Connected
                && !person.public_key.eq_ignore_ascii_case(account)
        })
        .map(|person| Target::Account {
            public_key: person.public_key.clone(),
        });
    let targets: Vec<_> = own_devices.chain(connected).collect();
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let offset = offset % targets.len();
    Ok(targets
        .iter()
        .cycle()
        .skip(offset)
        .take(targets.len().min(MAX_DISCOVERY_TARGETS))
        .cloned()
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_errors_identify_the_target_without_relabeling_session_errors() {
        use crate::signaling::{Envelope, Signal};
        let target = Target::Device {
            device_id: "b".repeat(64),
        };
        let encode = |body| {
            crate::signaling::encode(&Envelope {
                version: 1,
                from_instance: "a".repeat(64),
                to_instance: Some("e".repeat(64)),
                device_id: "local".into(),
                body,
            })
            .unwrap()
        };
        let discover = encode(Signal::Discover {
            nonce: "c".repeat(64),
        });
        assert_eq!(
            signaling_context(&discover, &target, false),
            "Discovery probe to device bbbbbbbbbbbb…"
        );
        let account = Target::Account {
            public_key: "other-account".into(),
        };
        assert_eq!(
            signaling_context(&discover, &account, false),
            "Discovery probe to account other-accoun…"
        );
        let stop = encode(Signal::Stop { id: "d".repeat(64) });
        assert_eq!(signaling_context(&stop, &target, true), "Desktop signaling");
        assert_eq!(
            signaling_context(&discover, &target, true),
            "Desktop signaling"
        );
        assert_eq!(
            signaling_context(b"invalid", &target, false),
            "Desktop signaling"
        );
    }

    fn device(id: &str, current: bool, revoked: bool) -> DeviceRecord {
        DeviceRecord {
            id: id.into(),
            name: id.into(),
            platform: "linux".into(),
            added_at: 1,
            last_seen_at: 1,
            current,
            revoked,
        }
    }

    fn person(id: &str, status: ConnectionStatus) -> AccountRecord {
        AccountRecord {
            public_key: id.into(),
            display_name: None,
            status,
            connected_at: None,
        }
    }

    #[test]
    fn own_account_requires_specific_current_linked_device() {
        let account = "owner";
        let devices = vec![
            device("this", true, false),
            device("revoked", false, true),
            device("other", false, false),
        ];
        assert!(
            select_targets(
                account,
                Some(Target::Account {
                    public_key: account.into()
                }),
                &[person(account, ConnectionStatus::Connected)],
                &devices,
                0
            )
            .is_err()
        );
        for id in ["this", "revoked", "absent"] {
            assert!(
                select_targets(
                    account,
                    Some(Target::Device {
                        device_id: id.into()
                    }),
                    &[],
                    &devices,
                    0
                )
                .is_err()
            );
        }
        assert_eq!(
            select_targets(
                account,
                Some(Target::Device {
                    device_id: "other".into()
                }),
                &[],
                &devices,
                0
            )
            .unwrap(),
            vec![Target::Device {
                device_id: "other".into()
            }]
        );
    }

    #[test]
    fn explicit_external_device_preserves_device_qualification() {
        let target = Target::AccountDevice {
            public_key: "peer".into(),
            device_id: "laptop".into(),
        };
        assert_eq!(
            select_targets(
                "owner",
                Some(target.clone()),
                &[person("peer", ConnectionStatus::Connected)],
                &[],
                0
            )
            .unwrap(),
            vec![target.clone()]
        );
        assert!(
            select_targets(
                "owner",
                Some(target),
                &[person("peer", ConnectionStatus::PendingIncoming)],
                &[],
                0
            )
            .is_err()
        );
    }

    #[test]
    fn broad_candidates_exclude_revoked_current_blocked_and_self() {
        let candidates = select_targets(
            "owner",
            None,
            &[
                person("peer", ConnectionStatus::Connected),
                person("owner", ConnectionStatus::Connected),
                person("blocked", ConnectionStatus::Blocked),
            ],
            &[
                device("this", true, false),
                device("revoked", false, true),
                device("other", false, false),
            ],
            0,
        )
        .unwrap();
        assert_eq!(
            candidates,
            vec![
                Target::Device {
                    device_id: "other".into()
                },
                Target::Account {
                    public_key: "peer".into()
                }
            ]
        );
    }

    #[test]
    fn exact_device_remains_selectable_beyond_broad_batch() {
        let devices: Vec<_> = (0..40)
            .map(|index| device(&format!("device-{index}"), false, false))
            .collect();
        assert_eq!(
            select_targets("owner", None, &[], &devices, 0)
                .unwrap()
                .len(),
            MAX_DISCOVERY_TARGETS
        );
        assert_eq!(
            select_targets(
                "owner",
                Some(Target::Device {
                    device_id: "device-39".into()
                }),
                &[],
                &devices,
                0
            )
            .unwrap(),
            vec![Target::Device {
                device_id: "device-39".into()
            }]
        );
    }

    #[test]
    fn error_retention_is_bounded_and_preserves_first_failure() {
        let mut errors = Vec::new();
        for index in 0..100 {
            retain_error(&mut errors, format!("failure-{index}"));
        }
        assert_eq!(errors.len(), MAX_RETAINED_ERRORS);
        assert_eq!(errors[0], "failure-0");
        assert_eq!(
            errors.last().unwrap(),
            "Further desktop signaling errors were omitted"
        );
    }

    #[test]
    fn successive_broad_pages_reach_later_targets_without_duplicates() {
        let devices: Vec<_> = (0..40)
            .map(|index| device(&format!("device-{index}"), false, false))
            .collect();
        let first = select_targets("owner", None, &[], &devices, 0).unwrap();
        let second = select_targets("owner", None, &[], &devices, MAX_DISCOVERY_TARGETS).unwrap();
        assert_eq!(second.len(), MAX_DISCOVERY_TARGETS);
        assert!(second.contains(&Target::Device {
            device_id: "device-39".into()
        }));
        let unique: std::collections::BTreeSet<_> = second
            .iter()
            .map(|target| match target {
                Target::Device { device_id } => device_id.as_str(),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(unique.len(), second.len());
        let combined: std::collections::BTreeSet<_> = first
            .iter()
            .chain(&second)
            .map(|target| match target {
                Target::Device { device_id } => device_id.as_str(),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(combined.len(), 40);
        assert!(
            select_targets("owner", None, &[], &[], usize::MAX)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn retired_queued_negotiations_are_not_reported_as_live_pending_work() {
        let (critical_tx, mut critical_rx) = mpsc::channel(4);
        let (_discovery_tx, mut discovery_rx) = mpsc::channel(1);
        let (retired, cancel) = watch::channel(false);
        critical_tx
            .try_send(Outbound {
                target: Target::Device {
                    device_id: "peer".into(),
                },
                payload: vec![],
                critical: true,
                cancel: Some(cancel),
                completion: None,
            })
            .unwrap();
        retired.send_replace(true);
        critical_tx
            .try_send(Outbound {
                target: Target::Device {
                    device_id: "peer".into(),
                },
                payload: vec![],
                critical: true,
                cancel: None,
                completion: None,
            })
            .unwrap();
        let mut errors = Vec::new();
        close_queues(&mut critical_rx, &mut discovery_rx, &mut errors);
        assert_eq!(
            errors,
            vec!["1 queued desktop signaling messages were not dispatched"]
        );
        assert!(
            critical_tx
                .try_send(Outbound {
                    target: Target::Device {
                        device_id: "peer".into()
                    },
                    payload: vec![],
                    critical: true,
                    cancel: None,
                    completion: None,
                })
                .is_err()
        );
    }

    #[test]
    fn discarded_stop_completion_reports_not_dispatched_without_waiting() {
        let (critical_tx, mut critical_rx) = mpsc::channel(1);
        let (discovery_tx, mut discovery_rx) = mpsc::channel(1);
        let (completion, mut completed) = oneshot::channel();
        let (discovery_completion, mut discovery_completed) = oneshot::channel();
        critical_tx
            .try_send(Outbound {
                target: Target::Device {
                    device_id: "peer".into(),
                },
                payload: vec![],
                critical: true,
                cancel: None,
                completion: Some(completion),
            })
            .unwrap();
        discovery_tx
            .try_send(Outbound {
                target: Target::Device {
                    device_id: "peer".into(),
                },
                payload: vec![],
                critical: false,
                cancel: None,
                completion: Some(discovery_completion),
            })
            .unwrap();
        let mut errors = Vec::new();
        close_queues(&mut critical_rx, &mut discovery_rx, &mut errors);
        assert_eq!(
            completed.try_recv().unwrap(),
            Err("Desktop signaling was discarded before dispatch".into())
        );
        assert_eq!(
            discovery_completed.try_recv().unwrap(),
            Err("Desktop discovery signaling was discarded before dispatch".into())
        );
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn deferred_failures_coalesce_by_operation_and_remain_bounded() {
        let mut pending = VecDeque::new();
        defer_failure(
            &mut pending,
            OutboxFailure {
                critical: false,
                error: "offline".into(),
                operation_id: None,
            },
            None,
        );
        assert!(pending.is_empty());
        for index in 0..100 {
            defer_failure(
                &mut pending,
                OutboxFailure {
                    critical: true,
                    error: format!("failure-{index}"),
                    operation_id: Some(index.to_string()),
                },
                None,
            );
        }
        assert_eq!(pending.len(), MAX_PENDING_FAILURES);
        defer_failure(
            &mut pending,
            OutboxFailure {
                critical: true,
                error: "updated failure".into(),
                operation_id: Some("99".into()),
            },
            None,
        );
        assert_eq!(pending.len(), MAX_PENDING_FAILURES);
        assert_eq!(pending.back().unwrap().failure.error, "updated failure");
    }

    #[test]
    fn retired_failures_are_pruned_without_evicting_live_session_failure() {
        let mut pending = VecDeque::new();
        let (_live, live) = watch::channel(false);
        defer_failure(
            &mut pending,
            OutboxFailure {
                critical: true,
                error: "live".into(),
                operation_id: Some("live".into()),
            },
            Some(live),
        );
        for index in 0..100 {
            let (retire, cancel) = watch::channel(false);
            defer_failure(
                &mut pending,
                OutboxFailure {
                    critical: true,
                    error: "retired".into(),
                    operation_id: Some(index.to_string()),
                },
                Some(cancel),
            );
            retire.send_replace(true);
        }
        defer_failure(
            &mut pending,
            OutboxFailure {
                critical: true,
                error: "terminal".into(),
                operation_id: Some("terminal".into()),
            },
            None,
        );
        assert_eq!(pending.len(), 2);
        assert_eq!(
            pending.front().unwrap().failure.operation_id.as_deref(),
            Some("live")
        );
        for index in 0..100 {
            defer_failure(
                &mut pending,
                OutboxFailure {
                    critical: true,
                    error: "terminal".into(),
                    operation_id: Some(format!("terminal-{index}")),
                },
                None,
            );
        }
        assert_eq!(pending.len(), MAX_PENDING_FAILURES);
        assert_eq!(
            pending.front().unwrap().failure.operation_id.as_deref(),
            Some("live")
        );
    }

    #[tokio::test]
    async fn full_failure_observer_does_not_block_stop_or_close_outbox() {
        use crate::signaling::{Envelope, Signal};
        use centeral_sdk::protocol::{Request, Response};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Root(std::path::PathBuf);
        impl Drop for Root {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(self.0.join("endpoint.json"));
                let _ = std::fs::remove_file(self.0.join("endpoint.json.lock"));
                let _ = std::fs::remove_dir(&self.0);
            }
        }
        struct Handler {
            discoveries: watch::Sender<usize>,
            stops: Arc<AtomicUsize>,
        }
        impl centeral_sdk::Handler for Handler {
            async fn handle(&self, _app_id: &str, request: Request) -> Response {
                if let Request::SendMessage { payload, .. } = request {
                    match crate::signaling::decode(&payload).map(|envelope| envelope.body) {
                        Ok(Signal::Discover { .. }) => {
                            let count = *self.discoveries.borrow();
                            self.discoveries.send_replace(count + 1);
                        }
                        Ok(Signal::Stop { .. }) => {
                            self.stops.fetch_add(1, Ordering::AcqRel);
                            return Response::Applied;
                        }
                        _ => {}
                    }
                }
                Response::Error {
                    code: "offline".into(),
                    message: "Controlled offline target".into(),
                }
            }
        }
        fn outbound(
            body: Signal,
            critical: bool,
            completion: Option<oneshot::Sender<Result<(), String>>>,
        ) -> Outbound {
            let payload = crate::signaling::encode(&Envelope {
                version: 1,
                from_instance: "a".repeat(64),
                to_instance: Some("b".repeat(64)),
                device_id: "owned-device".into(),
                body,
            })
            .unwrap();
            Outbound {
                target: Target::Device {
                    device_id: "owned-peer".into(),
                },
                payload,
                critical,
                cancel: None,
                completion,
            }
        }

        let root = Root(std::env::temp_dir().join(format!(
            "centeral-outbox-{}",
            crate::signaling::fresh_nonce()
        )));
        std::fs::create_dir(&root.0).unwrap();
        let endpoint_path = root.0.join("endpoint.json");
        let (discovery_count, mut observed_count) = watch::channel(0usize);
        let stops = Arc::new(AtomicUsize::new(0));
        let server = centeral_sdk::Server::bind(
            &endpoint_path,
            Handler {
                discoveries: discovery_count,
                stops: stops.clone(),
            },
        )
        .await
        .unwrap();
        let endpoint: centeral_sdk::Endpoint =
            serde_json::from_slice(&std::fs::read(&endpoint_path).unwrap()).unwrap();
        let (server_stop, mut server_shutdown) = watch::channel(false);
        let server_job =
            tokio::spawn(server.run_until(async move { cancelled(&mut server_shutdown).await }));
        let client = match Client::connect_to_endpoint(crate::APP_ID, endpoint).await {
            Ok(client) => Arc::new(client),
            Err(error) => {
                server_stop.send_replace(true);
                let _ = server_job.await;
                panic!("owned SDK fixture failed to connect: {error}");
            }
        };
        let (critical_tx, critical_rx) = mpsc::channel(8);
        let (discovery_tx, discovery_rx) = mpsc::channel(32);
        let (failures, mut observed_failures) = mpsc::channel(1);
        failures
            .try_send(OutboxFailure {
                critical: false,
                error: "observer already occupied".into(),
                operation_id: None,
            })
            .unwrap();
        let (stop, stopped) = watch::channel(false);
        let outbox_job = tokio::spawn(send_messages(
            client,
            critical_rx,
            discovery_rx,
            stopped,
            failures,
        ));
        let exercised: Result<(), String> = async {
            for _ in 0..31 {
                discovery_tx
                    .send(outbound(
                        Signal::Discover {
                            nonce: crate::signaling::fresh_nonce(),
                        },
                        false,
                        None,
                    ))
                    .await
                    .map_err(|_| "outbox closed during discovery".to_owned())?;
            }
            tokio::time::timeout(Duration::from_secs(10), async {
                while *observed_count.borrow_and_update() < 31 {
                    observed_count
                        .changed()
                        .await
                        .map_err(|_| "fixture discovery observer closed".to_owned())?;
                }
                Ok::<(), String>(())
            })
            .await
            .map_err(|_| "not all offline discoveries were dispatched".to_owned())??;
            let operation = "c".repeat(64);
            let (probe_completed, probe_result) = oneshot::channel();
            critical_tx
                .send(outbound(
                    Signal::Probe {
                        id: operation.clone(),
                        generation: 1,
                        want_control: false,
                        sharing: false,
                        route: crate::controller_route::SelectedRoute::Direct,
                    },
                    true,
                    Some(probe_completed),
                ))
                .await
                .map_err(|_| "outbox closed before probe".to_owned())?;
            let probe = tokio::time::timeout(Duration::from_secs(5), probe_result)
                .await
                .map_err(|_| "probe completion timed out".to_owned())?
                .map_err(|_| "probe completion was lost".to_owned())?;
            if probe.is_ok() {
                return Err("fixture probe unexpectedly succeeded".into());
            }
            let (stop_completed, stop_result) = oneshot::channel();
            critical_tx
                .send(outbound(
                    Signal::Stop {
                        id: operation.clone(),
                    },
                    true,
                    Some(stop_completed),
                ))
                .await
                .map_err(|_| "outbox closed before Stop".to_owned())?;
            tokio::time::timeout(Duration::from_secs(5), stop_result)
                .await
                .map_err(|_| "Stop was blocked by its failure observer".to_owned())?
                .map_err(|_| "Stop completion was lost".to_owned())??;
            let _ = observed_failures.recv().await;
            let deferred = tokio::time::timeout(Duration::from_secs(5), observed_failures.recv())
                .await
                .map_err(|_| {
                    "critical failure was not published after space became available".to_owned()
                })?
                .ok_or("failure observer closed")?;
            if !deferred.critical || deferred.operation_id.as_deref() != Some(operation.as_str()) {
                return Err("deferred critical failure lost its operation binding".into());
            }
            Ok(())
        }
        .await;
        stop.send_replace(true);
        let outbox_result = outbox_job.await;
        server_stop.send_replace(true);
        let server_result = server_job.await;
        assert!(exercised.is_ok(), "{exercised:?}");
        let retained = outbox_result.unwrap();
        assert!(
            !retained.is_empty(),
            "offline failures must remain in the bounded final report"
        );
        assert!(
            retained
                .iter()
                .any(|error| error.starts_with("Discovery probe to device owned-peer failed:")),
            "offline discovery must retain its actual destination"
        );
        assert!(
            retained
                .iter()
                .any(|error| error.starts_with("Desktop signaling failed:")),
            "the explicit Probe failure must retain its existing session error"
        );
        assert!(server_result.unwrap().is_ok());
        assert_eq!(stops.load(Ordering::Acquire), 1);
    }
}
